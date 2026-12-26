#!/usr/bin/env node
// The web page in a real browser: starts `ttam --demo -i 1 web` and a
// headless Edge or Chrome of its own, with a new temporary profile, drives
// the page over the DevTools protocol, and ends both again. A tab of its own
// drives the dialog that ends a session, where the demo ends nothing. Most
// of the time it waits for the page's next refresh, or to see that nothing
// happens, so its parts run side by side, each on a ttam web and a browser of
// its own. Node 22 or later, no package.
//
//   node scripts/web-smoke.mjs [ttam binary] [--browser <path>] [--hidden-ms <ms>] [--idle-ms <ms>] [--shots <dir>]
//
// The binary defaults to target/release/ttam. With --shots it also writes the
// live page, dark and light, at a few window sizes, a PLAN block open, a
// chosen row, forced colours, the dialog to end a session and its outcome, and the cases below
// as PNG files into <dir>. Some checks change
// the demo's snapshot answers in the browser before the page reads them:
// the longest values a user, an agent or a provider controls, an unusable
// sign-in, and a refresh that reorders the rows. It prints one line per check and the
// measured figures, never the link or its token, and exits 1 when a check
// fails. The token reaches the browser over the protocol, so it is in no
// process's command line.
import { AsyncLocalStorage } from "node:async_hooks";
import { execFile, spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const WINDOWS = process.platform === "win32";
const MACOS = process.platform === "darwin";
const LIVE_MS = 5000;
const ENDED_MS = 3000;
const BEGAN = performance.now();
/** How long ttam web may take to print its link. */
const STARTED_MS = 20_000;
/** How long the browser may take to open its DevTools port. Its first start
 * on a fresh Ubuntu runner took 12 to 17 s (Edge 158, 2026-11-30); a later
 * start takes 0.2 s. */
const BROWSER_MS = 60_000;

const args = process.argv.slice(2);
/** @param {string} name */
function option(name) {
  const at = args.indexOf(name);
  if (at === -1) return undefined;
  const [value] = args.splice(at, 2).slice(1);
  if (value === undefined) throw new Error(`${name} needs a value`);
  return value;
}
const browserPath = option("--browser") ?? findBrowser();
const hiddenMs = Number(option("--hidden-ms") ?? 30_000);
const idleMs = Number(option("--idle-ms") ?? 60_000);
const shots = option("--shots");
const SIZES = [
  [1920, 1080],
  [1440, 900],
  [1024, 768],
  [390, 844],
];
const ttamPath = args[0] ?? join(ROOT, "target", "release", WINDOWS ? "ttam.exe" : "ttam");

function findBrowser() {
  const candidates = WINDOWS
    ? [
        join(process.env["ProgramFiles(x86)"] ?? "", "Microsoft", "Edge", "Application", "msedge.exe"),
        join(process.env["ProgramFiles"] ?? "", "Microsoft", "Edge", "Application", "msedge.exe"),
        join(process.env["ProgramFiles"] ?? "", "Google", "Chrome", "Application", "chrome.exe"),
      ]
    : MACOS
      ? [
          "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
          "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        ]
      : ["/usr/bin/microsoft-edge", "/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser"];
  const found = candidates.find((path) => existsSync(path));
  if (found === undefined) throw new Error("no Edge or Chrome found: pass --browser <path>");
  return found;
}

let failed = false;
/** The origin of each ttam web that this script has ended. @type {Set<string>} */
const ended = new Set();
/** The tokens and marks of every run this script started. @type {string[]} */
const secrets = [];
/** Any text this script prints, with the runs' tokens and marks taken out. @param {string} text */
const clean = (text) => {
  for (const secret of secrets) text = text.split(secret).join("<secret>");
  return text;
};
/** The part of the check that runs: several do at a time, so each line names its own. @type {AsyncLocalStorage<string>} */
const running = new AsyncLocalStorage();
/** @param {string} mark @param {string} what */
function say(mark, what) {
  const part = running.getStore();
  console.log(`${mark} ${part === undefined ? "" : `${part}: `}${clean(what)}`);
}
/** Every tab this script opened. @type {{ part: string | undefined, name: string, origin: string, url: string, console: string[], problems: string[] }[]} */
const tabs = [];
/** How many of a tab's last console lines the first failure shows. */
const CONSOLE_LINES = 5;
/** @param {boolean} ok @param {string} what */
function check(ok, what) {
  say(ok ? "ok  " : "FAIL", what);
  if (!ok) failFirst();
}
/** @param {string} what */
const note = (what) => say("    ", what);
/**
 * Marks the run failed and, the first time, prints what tells a slow machine
 * from a defect: the time since the start, and the address and last console
 * lines of each tab of the part that failed.
 */
function failFirst() {
  if (failed) return;
  failed = true;
  note(`at ${((performance.now() - BEGAN) / 1000).toFixed(1)} s`);
  for (const tab of tabs.filter(({ part }) => part === running.getStore())) {
    note(`${tab.name}: ${tab.url}`);
    for (const line of tab.console) note(`  ${line}`);
  }
}
const sleep = (/** @type {number} */ ms) => new Promise((resolve) => setTimeout(resolve, ms));

/** @param {import("node:child_process").ChildProcess} child */
function exited(child, ms) {
  if (child.exitCode !== null || child.signalCode !== null) return Promise.resolve(true);
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), ms);
    child.once("exit", () => {
      clearTimeout(timer);
      resolve(true);
    });
  });
}

/**
 * Starts ttam web and reads what it prints until the stop line.
 * @returns {Promise<{ child: import("node:child_process").ChildProcessWithoutNullStreams, origin: string, token: string, run: string, banner: string[] }>}
 */
function startTtam() {
  const child = spawn(ttamPath, ["--demo", "-i", "1", "web"], { stdio: ["ignore", "pipe", "inherit"] });
  return new Promise((resolve, reject) => {
    let out = "";
    let settled = false;
    /** Ends the start: ttam goes too unless it started. @param {string | null} why */
    const settle = (why) => {
      if (settled) return false;
      settled = true;
      clearTimeout(timer);
      if (why !== null) {
        child.kill();
        reject(new Error(why));
      }
      return true;
    };
    // A ttam that exits early or prints nothing must not hold the check.
    const timer = setTimeout(() => settle(`ttam printed no link within ${STARTED_MS} ms`), STARTED_MS);
    child.on("error", (error) => settle(`ttam did not start: ${error.message}`));
    child.on("exit", (code, signal) => settle(`ttam exited before it printed its link (code ${code}, signal ${signal})`));
    child.stdout.setEncoding("utf8");
    child.stdout.on("data", (chunk) => {
      out += chunk;
      if (settled || !/Ctrl-C stops it\.\r?\n/.test(out)) return;
      const link = /^TTAM web: (http:\/\/127\.0\.0\.1:[0-9]+)\/#token=([0-9a-f]{64})&run=([0-9a-f]{64})\r?\n/.exec(out);
      if (link === null) return void settle("ttam web's first line is not a link to 127.0.0.1 with a token and a fingerprint");
      const [, origin = "", token = "", run = ""] = link;
      secrets.push(token, run);
      settle(null);
      resolve(/** @type {any} */ ({ child, origin, token, run, banner: out.split(/\r?\n/).slice(1, -1) }));
    });
  });
}

/** Starts the browser on a new profile and connects to it. */
async function startBrowser(profile) {
  const child = spawn(
    browserPath,
    [
      "--headless=new",
      "--remote-debugging-port=0",
      `--user-data-dir=${profile}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-extensions",
      "--disable-sync",
      "--disable-default-apps",
      "--disable-background-networking",
      "--disable-component-update",
      "about:blank",
    ],
    { stdio: ["ignore", "ignore", "pipe"] },
  );
  // What the browser said, for the error when it does not start.
  let said = "";
  child.stderr.setEncoding("utf8");
  child.stderr.on("data", (chunk) => (said = (said + chunk).slice(-4000)));
  const portFile = join(profile, "DevToolsActivePort");
  // The browser is still writing the file while this reads it: until it
  // holds both lines, a missing file or one Windows keeps locked is "not yet".
  let lines = [];
  for (let waited = 0; lines.length < 2; waited += 50) {
    if (waited > BROWSER_MS || child.exitCode !== null) {
      const how = child.exitCode === null ? `still running after ${BROWSER_MS / 1000} s` : `exit code ${child.exitCode}`;
      child.kill();
      throw new Error(`the browser opened no DevTools port (${browserPath}, ${how}):
${said.trim()}`);
    }
    try {
      lines = readFileSync(portFile, "utf8").split("\n").filter(Boolean);
    } catch (error) {
      if (!["ENOENT", "EBUSY"].includes(/** @type {any} */ (error).code)) throw error;
    }
    if (lines.length < 2) await sleep(50);
  }
  const socket = new WebSocket(`ws://127.0.0.1:${lines[0]}${lines[1]}`);
  await new Promise((resolve, reject) => {
    socket.addEventListener("open", resolve, { once: true });
    socket.addEventListener("error", () => reject(new Error("no DevTools connection")), { once: true });
  });
  return { child, cdp: protocol(socket) };
}

/** A DevTools protocol connection with flattened sessions. @param {WebSocket} socket */
function protocol(socket) {
  let next = 1;
  /** @type {Map<number, { method: string, resolve: (v: any) => void, reject: (e: Error) => void }>} */
  const pending = new Map();
  /** @type {((message: any) => void)[]} */
  const listeners = [];
  socket.addEventListener("message", (event) => {
    const message = JSON.parse(String(event.data));
    if (message.id !== undefined) {
      const call = pending.get(message.id);
      pending.delete(message.id);
      if (message.error) call?.reject(new Error(`${call?.method}: ${message.error.message}`));
      else call?.resolve(message.result);
    } else for (const listen of listeners) listen(message);
  });
  return {
    /** @param {string} method @param {object} [params] @param {string} [sessionId] */
    send(method, params = {}, sessionId) {
      const id = next++;
      socket.send(JSON.stringify({ id, method, params, ...(sessionId ? { sessionId } : {}) }));
      return new Promise((resolve, reject) => pending.set(id, { method, resolve, reject }));
    },
    /** @param {(message: any) => void} listen */
    on: (listen) => void listeners.push(listen),
    close: () => socket.close(),
  };
}

/** A tab and what it saw: its problems, its requests and their sizes. */
async function openTab(cdp, name, origin, newWindow = false) {
  const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank", newWindow });
  const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
  const tab = {
    part: running.getStore(),
    name,
    origin,
    targetId,
    /** @type {string[]} */
    problems: [],
    /** @type {{ url: string, at: number }[]} */
    requests: [],
    /** @type {Map<string, string>} */
    urls: new Map(),
    /** Bytes received per URL path. @type {Map<string, number>} */
    bytes: new Map(),
    /** Generations of the snapshot answers, in order of arrival. @type {number[]} */
    generations: [],
    /** The browser's connection of each snapshot answer, in order of arrival. @type {string[]} */
    snapshotConnections: [],
    /** What changes each snapshot answer before the page reads it, while the Fetch domain is on. @type {((snapshot: any) => void) | null} */
    rewrite: null,
    /** The paused answers being changed. @type {Set<Promise<void>>} */
    rewriting: new Set(),
    /** @param {string} method @param {object} [params] */
    send: (method, params) => cdp.send(method, params, sessionId),
    /** Calls waiting for an event of this tab; each returns true once it has what it waits for. @type {Set<(method: string, params: any) => boolean>} */
    waiting: new Set(),
    /** The address of its document. */
    url: "about:blank",
    /** Its last console lines, with the time they came. @type {string[]} */
    console: [],
  };
  tabs.push(tab);
  const at = () => `${((performance.now() - BEGAN) / 1000).toFixed(1)} s`;
  /** A problem, with the tab and the time it came. @param {string} what */
  const problem = (what) => tab.problems.push(`${name} at ${at()}: ${what}`);
  cdp.on((message) => {
    if (message.sessionId !== sessionId) return;
    const { method, params } = message;
    for (const wait of tab.waiting) if (wait(method, params)) tab.waiting.delete(wait);
    if ((method === "Page.frameNavigated" && params.frame.parentId === undefined) || method === "Page.navigatedWithinDocument") {
      tab.url = params.frame?.url ?? params.url;
    }
    if (method === "Runtime.consoleAPICalled") {
      tab.console = [...tab.console, `${at()} ${params.type}: ${params.args.map((a) => a.value ?? a.description).join(" ")}`].slice(-CONSOLE_LINES);
    }
    if (method === "Runtime.exceptionThrown") problem(`exception: ${params.exceptionDetails.text} ${params.exceptionDetails.exception?.description ?? ""}`);
    if (method === "Runtime.consoleAPICalled" && (params.type === "error" || params.type === "warning" || params.type === "assert")) {
      problem(`console ${params.type}: ${params.args.map((a) => a.value ?? a.description).join(" ")}`);
    }
    if (method === "Log.entryAdded" && (params.entry.level === "error" || params.entry.level === "warning")) {
      const { source, level, text, url = "" } = params.entry;
      // A request to a server this script ended fails, as it should.
      const ending = ended.has(origin) && source === "network" && url.startsWith(origin);
      if (!ending) problem(`log ${source} ${level}: ${text} ${url}`);
    }
    if (method === "Audits.issueAdded") problem(`issue: ${params.issue.code}`);
    // Fetch.disable lets the browser continue an answer still paused, so one
    // that pauses after the rewrite ended is left to it.
    if (method === "Fetch.requestPaused" && tab.rewrite !== null) {
      const { requestId, responseStatusCode, responseHeaders = [] } = params;
      const change = tab.rewrite;
      const done = tab
        .send("Fetch.getResponseBody", { requestId })
        .then(({ body, base64Encoded }) => {
          const line = JSON.parse(base64Encoded ? Buffer.from(body, "base64").toString("utf8") : body);
          if (responseStatusCode === 200) change(line.snapshot);
          const out = Buffer.from(JSON.stringify(line), "utf8");
          const headers = responseHeaders.filter((/** @type {any} */ h) => h.name.toLowerCase() !== "content-length");
          headers.push({ name: "Content-Length", value: String(out.length) });
          return tab.send("Fetch.fulfillRequest", { requestId, responseCode: responseStatusCode, responseHeaders: headers, body: out.toString("base64") });
        })
        .catch((/** @type {Error} */ error) => void problem(`rewrite: ${error.message}`))
        .finally(() => tab.rewriting.delete(done));
      tab.rewriting.add(done);
    }
    if (method === "Network.requestWillBeSent") {
      const url = new URL(params.request.url);
      tab.requests.push({ url: url.pathname, at: performance.now() });
      tab.urls.set(params.requestId, url.pathname);
    }
    // A connection id of 0 or none is no connection of the server's.
    const connection = params.response?.connectionId;
    if (method === "Network.responseReceived" && connection && new URL(params.response.url).pathname === "/api/snapshot") {
      tab.snapshotConnections.push(String(connection));
    }
    if (method === "Network.loadingFinished") {
      const path = tab.urls.get(params.requestId);
      if (path !== undefined) tab.bytes.set(path, params.encodedDataLength);
      if (path === "/api/snapshot") {
        tab
          .send("Network.getResponseBody", { requestId: params.requestId })
          .then(({ body }) => tab.generations.push(JSON.parse(body).snapshot.generation))
          .catch(() => {});
      }
    }
  });
  for (const domain of ["Runtime", "Log", "Network", "Page", "Audits"]) await tab.send(`${domain}.enable`);
  await tab.send("Page.setLifecycleEventsEnabled", { enabled: true });
  return tab;
}

/** @param {any} tab @param {string} expression */
async function evaluate(tab, expression) {
  const { result } = await tab.send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise: true });
  return result.value;
}

/** The column headers the page shows. */
const HEADERS = `[...document.querySelectorAll("#agents [role=columnheader]")].filter((c) => c.checkVisibility()).map((c) => c.innerText).join(" ")`;
/** The demo's first row in the terminal's order: the oldest Claude Code session. */
const FIRST_ROW = "claude-dev-72";

/** Waits until `expression` gives a value other than null; that value, or null. */
async function waitFor(tab, expression, within) {
  const began = performance.now();
  while (performance.now() - began <= within) {
    const value = await evaluate(tab, expression).catch(() => null);
    if (value !== null && value !== undefined) return value;
    await sleep(50);
  }
  return null;
}

const statusOf = (tab) => evaluate(tab, `document.getElementById("status")?.dataset.status ?? null`);

/** Waits until the tab's status is one of `states`; the time it took, or null. */
async function waitStatus(tab, states, within) {
  const began = performance.now();
  while (performance.now() - began <= within) {
    const status = await statusOf(tab).catch(() => null);
    if (states.includes(status)) return Math.round(performance.now() - began);
    await sleep(50);
  }
  return null;
}

/** @param {Promise<boolean>} ready @param {number} ms */
async function inTime(ready, ms) {
  /** @type {NodeJS.Timeout | undefined} */
  let timer;
  try {
    const late = new Promise((resolve) => (timer = setTimeout(() => resolve(false), ms)));
    return await Promise.race([ready, late]);
  } finally {
    clearTimeout(timer);
  }
}

/**
 * The first callback runs before paint. Take measurements on the next frame,
 * after the browser has drawn the new layout. Only for a visible tab.
 * @param {any} tab @param {string} action
 */
async function afterPaint(tab, action) {
  const painted = evaluate(tab, "new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve(true))))");
  if (!(await inTime(painted, LIVE_MS))) throw new Error(`${tab.name}: no frame within ${LIVE_MS} ms after ${action}`);
}

/**
 * Sends `method`, Page.navigate or Page.reload, and waits until the new
 * document has loaded. Their answer comes when the load has only begun, and a
 * document from another site commits in another renderer: a page call sent
 * before then reaches the frame that is going away and fails with "Not
 * attached to an active page". A navigation that only changes the fragment
 * loads nothing.
 * @param {any} tab @param {"Page.navigate" | "Page.reload"} method @param {object} [params]
 * @param {number} [within] How long the load may take.
 */
async function load(tab, method, params = {}, within = LIVE_MS) {
  const { frameTree } = await tab.send("Page.getFrameTree");
  const { id, loaderId: before } = frameTree.frame;
  /** @type {(method: string, params: any) => boolean} */
  let wait = () => false;
  /** @type {Promise<boolean>} */
  const loaded = new Promise((resolve) => {
    wait = (event, p) => {
      const done = event === "Page.lifecycleEvent" && p.name === "load" && p.frameId === id && p.loaderId !== before;
      if (done) resolve(true);
      return done;
    };
    tab.waiting.add(wait);
  });
  try {
    const answer = await tab.send(method, params);
    if (answer.errorText) throw new Error(`${method}: ${answer.errorText}`);
    if (method === "Page.navigate" && answer.loaderId === undefined) return;
    if (!(await inTime(loaded, within))) throw new Error(`${method}: no new document loaded within ${within} ms (the tab sent ${tab.requests.length} requests)`);
  } finally {
    tab.waiting.delete(wait);
  }
}

/** @param {any} tab @param {string} url @param {number} [within] */
const navigate = (tab, url, within) => load(tab, "Page.navigate", { url }, within);

/** Writes the tab's page in each colour scheme and size into `dir`, the phone's whole page too. */
async function shoot(tab, dir) {
  for (const scheme of ["dark", "light"]) {
    await tab.send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: scheme }] });
    for (const [width, height] of SIZES) {
      await resize(tab, width, height);
      note(`${scheme} ${width}x${height}: ${await evaluate(tab, HEADERS)}; PLAN ${await evaluate(tab, PLAN_BLOCKS)}`);
      await capture(tab, join(dir, `web-${scheme}-${width}x${height}.png`));
      if (width < 600) await capture(tab, join(dir, `web-${scheme}-${width}x${height}-page.png`), true);
    }
  }
  await tab.send("Emulation.clearDeviceMetricsOverride");
  await tab.send("Emulation.setEmulatedMedia", { features: [] });
  note(`shots: ${SIZES.length * 2 + 2} in ${dir}`);
}

/** @param {any} tab @param {number} width @param {number} height @param {number} [scale] */
async function resize(tab, width, height, scale = 1) {
  await emulate(tab, width, height, scale);
  await afterPaint(tab, `resize to ${width}x${height}`);
}

/** @param {any} tab @param {number} width @param {number} height @param {number} [scale] */
function emulate(tab, width, height, scale = 1) {
  return tab.send("Emulation.setDeviceMetricsOverride", { width, height, deviceScaleFactor: scale, mobile: width < 600 });
}

/** @param {any} tab @param {string} file @param {boolean} [whole] The whole page rather than the viewport. */
async function capture(tab, file, whole = false) {
  const { data } = await tab.send("Page.captureScreenshot", { format: "png", captureBeyondViewport: whole });
  writeFileSync(file, Buffer.from(data, "base64"));
}

/** Presses `key` as a keyboard does. @param {any} tab @param {string} key @param {() => Promise<void>} [hold] */
async function press(tab, key, hold) {
  const codes = { Tab: 9, Enter: 13, Escape: 27, ArrowDown: 40, ArrowUp: 38, " ": 32, "?": 191, w: 87 };
  const code = /** @type {Record<string, number>} */ (codes)[key];
  const name = key === " " ? "Space" : key === "?" ? "Slash" : key;
  const text = key === "Enter" ? { text: "\r" } : key.length === 1 ? { text: key } : {};
  await tab.send("Input.dispatchKeyEvent", { type: "keyDown", key, code: name, windowsVirtualKeyCode: code, ...text });
  try {
    await (hold?.() ?? sleep(0));
  } finally {
    await tab.send("Input.dispatchKeyEvent", { type: "keyUp", key, code: name, windowsVirtualKeyCode: code });
  }
  await afterPaint(tab, `press ${JSON.stringify(key)}`);
}

/** Clicks the middle of `selector`, scrolled into view. @param {any} tab @param {string} selector @param {() => Promise<void>} [hold] */
async function click(tab, selector, hold) {
  const box = await evaluate(tab, `(() => { const e = document.querySelector(${JSON.stringify(selector)}); e.scrollIntoView({ block: "nearest" }); const r = e.getBoundingClientRect(); return [r.x + r.width / 2, r.y + r.height / 2]; })()`);
  const mouse = (/** @type {string} */ type) => tab.send("Input.dispatchMouseEvent", { type, x: box[0], y: box[1], button: "left", clickCount: 1 });
  await mouse("mousePressed");
  try {
    await (hold?.() ?? sleep(0));
  } finally {
    await mouse("mouseReleased");
  }
  await afterPaint(tab, `click ${selector}`);
}

/** @param {any} tab @param {number} from @param {number} to @param {number} y */
async function drag(tab, from, to, y) {
  const mouse = (/** @type {string} */ type, /** @type {number} */ x) =>
    tab.send("Input.dispatchMouseEvent", { type, x, y, button: "left", buttons: type === "mouseReleased" ? 0 : 1, clickCount: 1 });
  await mouse("mousePressed", from);
  try {
    await mouse("mouseMoved", to);
  } finally {
    await mouse("mouseReleased", to);
  }
  await afterPaint(tab, "drag over an agent name");
}

/** What DETAILS names, or null while it is hidden. */
const DETAILS = `document.getElementById("details-pane").hidden ? null : document.getElementById("details-heading").textContent`;
/** Of the row with the focus and of DETAILS, its heading and each section, what is in the window. */
const IN_WINDOW = `(() => {
  const inside = ({ top, bottom }) => top > -1 && bottom < innerHeight + 1;
  const row = document.activeElement.getBoundingClientRect();
  const parts = [...document.querySelectorAll("#details-heading, #details > *")].map((part) => inside(part.getBoundingClientRect()));
  const pane = document.getElementById("details-pane").getBoundingClientRect();
  return { row: inside(row), top: row.top < 40, parts, high: pane.height > innerHeight, start: pane.top > -1 && pane.top < 40 };
})()`;
/** The agent row with the keyboard's focus. */
const FOCUSED = `document.activeElement?.dataset?.rowId ?? null`;

/** The focused PLAN block's head: its label, whether it is open, and its block's details, or null where no head has the focus. */
const HEAD = `(() => {
  const head = document.activeElement;
  if (!head?.classList.contains("b-head")) return null;
  return { label: head.getAttribute("aria-label"), expanded: head.getAttribute("aria-expanded"), details: head.closest(".block").querySelector(".b-details")?.innerText ?? null };
})()`;

/** What each group line of AGENTS shows of its usage: its text where it is whole within its room on the line, `hidden` where it wrapped away, `cut` where it is partly shown. */
const USAGE = `[...document.querySelectorAll("#agents .group .c-title")].map((cell) => {
  const said = cell.querySelector(".said");
  if (said === null) return "none";
  const [c, room, s] = [cell, said.parentElement, said].map((e) => e.getBoundingClientRect());
  if (s.top < c.top - 1 || s.bottom > c.bottom + 1) return "hidden";
  return s.right <= room.right + 1 ? said.innerText.replace(/\\s+/g, " ") : "cut";
})`;

/**
 * A group line's usage and a PLAN block opened and closed by keys and by a
 * tap, open across a refresh; with `dir`, shots of the page with one block
 * open at each width.
 */
async function openBlock(tab, dir) {
  await resize(tab, 1440, 900);
  const usage = await evaluate(tab, USAGE);
  check(usage.length === 4 && usage.every((u) => /^(✗ )?\S.* +\d+% \S.*[●○]/u.test(u)), `1440px: each group line shows its account's main limit, share, reset and state (${usage.join(" | ")})`);
  await evaluate(tab, `document.activeElement?.blur(), window.scrollTo(0, 0)`);
  await press(tab, "Tab");
  const closed = await evaluate(tab, HEAD);
  check(closed?.expanded === "false" && closed.details === null, `Tab lands on the first PLAN block's head, a button that says it is closed (${closed?.label})`);
  await press(tab, "Enter");
  const opened = await evaluate(tab, HEAD);
  const lines = opened?.details?.split("\n") ?? [];
  check(opened?.expanded === "true" && lines.some((l) => l.startsWith("source")) && lines.some((l) => l.startsWith("read")), `Enter opens it to its account's details (${lines.slice(0, 4).join(" / ")})`);
  await sleep(1200);
  const kept = await evaluate(tab, HEAD);
  check(kept?.expanded === "true" && kept.details !== null && kept.label === opened?.label, "a refresh keeps it open and the focus on its head");
  if (dir !== undefined) {
    for (const [width, height] of SIZES) {
      await resize(tab, width, height);
      await evaluate(tab, `window.scrollTo(0, 0)`);
      note(`open block at ${width}x${height}: group lines ${(await evaluate(tab, USAGE)).join(" | ")}`);
      await capture(tab, join(dir, `web-dark-${width}x${height}-open.png`));
    }
    await resize(tab, 1440, 900);
  }
  await press(tab, " ");
  const shut = await evaluate(tab, HEAD);
  check(shut?.expanded === "false" && shut.details === null, "Space closes it, the focus still on its head");
  await resize(tab, 390, 844);
  const tapped = `document.querySelector("#plan .block:nth-child(2)")`;
  await click(tab, "#plan .block:nth-child(2) .b-limit");
  check((await evaluate(tab, `${tapped}.querySelector(".b-head").getAttribute("aria-expanded") + " " + (${tapped}.querySelector(".b-details") !== null)`)) === "true true", "390px: a tap on a block's limit line opens it");
  await click(tab, "#plan .block:nth-child(2) .b-details");
  check((await evaluate(tab, `${tapped}.querySelector(".b-details") !== null`)) === true, "and a tap on its details leaves it open");
  await click(tab, "#plan .block:nth-child(2) .b-head");
  check((await evaluate(tab, `${tapped}.querySelector(".b-head").getAttribute("aria-expanded") + " " + (${tapped}.querySelector(".b-details") !== null)`)) === "false false", "and a tap on its head closes it");

  const next = await evaluate(tab, `document.querySelectorAll("#plan .b-names")[2].textContent`);
  await evaluate(tab, `${tapped}.querySelector(".b-head").focus()`);
  await press(tab, "?");
  await rewritten(tab, (s) => s.account_usage.splice(1, 1), async () => {
    await press(tab, "?");
    const back = await evaluate(tab, `document.activeElement.querySelector(".b-names")?.textContent ?? null`);
    check(next && back === next, "HELP returns to the next PLAN account when the second one is gone");
  });
  await tab.send("Emulation.clearDeviceMetricsOverride");
}

/**
 * HELP by its key, from the row that has the focus, and every way back; shots with `dir`.
 * @param {any} tab @param {readonly string[]} ids The rows' IDs. @param {string} [dir]
 */
async function helpByKey(tab, ids, dir) {
  const place = `[scrollY, document.querySelector("#help").checkVisibility(), document.activeElement === document.body ? "nothing" : document.activeElement.id || (${FOCUSED})]`;
  const at = async () => JSON.stringify(await evaluate(tab, place));
  const open = async () => {
    await press(tab, "?");
    const seen = await evaluate(tab, `(() => { const title = document.querySelector("#help-heading").getBoundingClientRect(); return title.top >= 0 && title.bottom < innerHeight; })()`);
    return seen && JSON.parse(await at()).slice(1).join() === "true,help-head";
  };
  // On a phone HELP is far below the sessions, so every way back scrolls.
  await resize(tab, 390, 844);
  await evaluate(tab, `document.querySelector('[data-row-id="${ids[6]}"]').focus()`);
  const row = await at();
  check(JSON.parse(row)[0] > 0 && row.endsWith(`false,${JSON.stringify(ids[6])}]`), `390px: a row down the page has the focus (${row})`);
  check(await open(), "? opens HELP, brings its title into view and gives it the focus");
  await press(tab, "?");
  check((await at()) === row, `? again closes HELP, with the focus and the page where they were (${row}, ${await at()})`);
  await open();
  await press(tab, "Escape");
  check((await at()) === row, `so does Escape (${await at()})`);
  for (const text of ["#help dd", "#help-heading"]) {
    await open();
    await click(tab, text);
    await press(tab, "Escape");
    check((await at()) === row, `so does Escape after a click on ${text} (${await at()})`);
  }
  await open();
  await click(tab, "#help-head");
  await evaluate(tab, `document.querySelector('[data-row-id="${ids[6]}"]').focus()`);
  await click(tab, "#help-head");
  await press(tab, "?");
  check((await at()).endsWith('false,"help-head"]'), `HELP opened by hand closes in its place (${await at()})`);
  await evaluate(tab, `document.querySelector('[data-row-id="${ids[3]}"]').focus()`);
  await open();
  await evaluate(tab, `document.querySelector('[data-row-id="${ids[6]}"]').focus()`);
  await press(tab, "?");
  check((await at()).endsWith(`false,${JSON.stringify(ids[6])}]`), `a row chosen beside HELP keeps the focus (${await at()})`);
  await evaluate(tab, `document.activeElement.blur(), window.scrollTo(0, 0)`);
  await open();
  await press(tab, "?");
  check((await at()) === '[0,false,"nothing"]', `from the top of the page ? leads back to it (${await at()})`);
  await press(tab, "Tab");
  check(await evaluate(tab, `document.activeElement === document.querySelector("[data-block] button")`), `and Tab then goes to the first account (${await at()})`);
  await evaluate(tab, `document.activeElement.blur(), window.scrollTo(0, 0)`);
  for (const [width, height] of [[1440, 900], [1024, 844], [390, 844]]) {
    await resize(tab, width, height);
    check(await open(), `${width}px: ? brings HELP's title into view`);
    const wide = await evaluate(tab, `[...document.querySelectorAll("#help dd")].every((text) => text.scrollWidth <= text.clientWidth) && document.documentElement.scrollWidth <= innerWidth`);
    check(wide, `${width}px: HELP is not cut and nothing scrolls sideways`);
    if (dir !== undefined) await capture(tab, join(dir, `web-dark-${width}x${height}-help.png`));
    await press(tab, "?");
  }
}

/** The filter by keys and by pointer, from a row and back; shots with `dir`. @param {any} tab @param {string} [dir] */
async function filterByKey(tab, dir) {
  const state = `(() => {
    const rows = [...document.querySelectorAll("#agents > .agent")];
    return [document.activeElement?.id || document.activeElement?.dataset.rowId, document.getElementById("filter").value, document.getElementById("filter-found").textContent, rows.length, rows.filter((row) => row.tabIndex >= 0).length].join(" | ");
  })()`;
  const type = async (/** @type {string} */ text) => {
    for (const key of text) await press(tab, key);
  };
  await resize(tab, 1440, 900);
  // The row is first the parent of a match and then gone.
  const from = "claude-ttam-ui-explore";
  await evaluate(tab, `document.querySelector('[data-row-id="${from}"]').focus()`);
  await press(tab, "/");
  // Keys that open a pane elsewhere are only letters here.
  await type("scouttRW?");
  const typed = await evaluate(tab, state);
  check(typed === "filter | scouttRW? | 0 of 17 | 0 | 0" && !(await evaluate(tab, `[...document.querySelectorAll("details")].some((pane) => pane.open)`)), `/ goes to the filter, where a key is a letter (${typed})`);
  await press(tab, "Escape");
  check((await evaluate(tab, state)) === `${from} |  |  | 17 | 1`, `Escape clears the filter and goes back to the row (${await evaluate(tab, state)})`);
  await press(tab, "/");
  await type("scout");
  const intercepted = await evaluate(tab, `(() => {
    const field = document.getElementById("filter");
    for (const key of ["ArrowDown", "Enter"]) {
      for (const flag of ["shiftKey", "altKey", "ctrlKey", "metaKey", "isComposing"]) {
        const event = new KeyboardEvent("keydown", { key, [flag]: true, bubbles: true, cancelable: true });
        if (!field.dispatchEvent(event) || document.activeElement !== field) return flag + " " + key;
      }
    }
    return null;
  })()`);
  check(intercepted === null, `the filter keeps focus through modified keys and composition${intercepted ? ", lost on " + intercepted : ""}`);
  await press(tab, "ArrowDown");
  check((await evaluate(tab, FOCUSED)) === "claude-ttam-ui-scout", "plain ArrowDown goes from the filter to the match");
  await press(tab, "/");
  check((await evaluate(tab, state)).startsWith("filter | scout |"), "/ returns to the filter with the same search");
  await press(tab, "Enter");
  const found = await evaluate(tab, state);
  check(found === "claude-ttam-ui-scout | scout | 1 of 17 + 2 parents | 3 | 1", `Enter goes to the match, below two parents that are not to choose (${found})`);
  await press(tab, "Enter");
  const details = await evaluate(tab, DETAILS);
  await press(tab, "Escape");
  check(details !== null && (await evaluate(tab, DETAILS)) === details && (await evaluate(tab, state)) === "claude-ttam-ui-scout |  |  | 17 | 1", "Escape on a row clears the filter first and keeps DETAILS");
  await press(tab, "Escape");
  check((await evaluate(tab, DETAILS)) === null, "and then hides DETAILS");
  await press(tab, "/");
  await type("working");
  await press(tab, "Enter");
  const working = await evaluate(tab, FOCUSED);
  const matches = await evaluate(tab, `[...document.querySelectorAll("#agents > .agent[data-row-id]")].map((row) => row.dataset.rowId)`);
  const below = matches[matches.indexOf(working) + 1];
  const idles = (/** @type {any} */ s) => (s.agents.find((/** @type {any} */ agent) => agent.row_id === working).activity = "idle");
  await rewritten(tab, idles, async () => {
    const next = await evaluate(tab, FOCUSED);
    check(working === "claude-ttam-ui-scout" && below !== undefined && next === below, `the focus goes on to the next match when its row is none any more (${working}, ${next})`);
  });
  const onlyMatch = async () => {
    await press(tab, "/");
    await type("scout working");
    await press(tab, "Enter");
  };
  // The row with the focus, and whether it is in view.
  const stands = `(() => { const { top, bottom } = document.activeElement.getBoundingClientRect(); return [${FOCUSED}, top > -1 && bottom < innerHeight + 1]; })()`;
  await resize(tab, 320, 640);
  for (const [opens, on, ...keys] of [
    ["", "", "Escape"],
    ["", "", "/", "Escape"],
    ["t", "timeline-head", "Escape", "Escape"],
    ["W", "pauses-head", "Escape", "Escape"],
  ]) {
    await onlyMatch();
    if (opens !== "") await press(tab, opens);
    await rewritten(tab, idles, async () => {
      const none = await evaluate(tab, state);
      for (const key of keys) await press(tab, key);
      const [back, seen] = await evaluate(tab, stands);
      await press(tab, "ArrowDown");
      const next = await evaluate(tab, FOCUSED);
      check(none === `${on} | scout working | 0 of 17 | 0 | 0` && back === working && seen && next !== null && next !== back, `${opens} ${keys.join(" ")}: the keys go on in view from the only match once it is none any more (${none}, ${back}, ${seen}, ${next})`);
    });
  }
  // An empty snapshot can take every row away for a single refresh.
  const centerLast = () => evaluate(tab, `(() => {
    const row = [...document.querySelectorAll("#agents [data-row-id]")].at(-1);
    row.focus();
    row.scrollIntoView({ block: "center" });
  })()`);
  await centerLast();
  const [last, visible] = await evaluate(tab, stands);
  await rewritten(tab, (s) => (s.agents = []), async () => {
    check(await evaluate(tab, 'document.activeElement.matches("#agents > .empty")') && (await evaluate(tab, stands))[1], "the no-agents message holds the focus in view");
    const free = await evaluate(tab, `["Enter", " "].every(key => {
      const message = document.activeElement;
      const send = type => message.dispatchEvent(new KeyboardEvent(type, { key, bubbles: true, cancelable: true }));
      const down = send("keydown");
      const up = send("keyup");
      return down && up;
    })`);
    check(free, "an empty table leaves Enter and Space to the browser");
  });
  const [returned, showing] = await evaluate(tab, stands);
  check(last !== null && visible && returned === last && showing, "the last agent gets the focus back in view");

  // Leave the last row below the fold, with room for the empty message.
  const fold = await evaluate(tab, "Math.floor(document.activeElement.getBoundingClientRect().top + scrollY)");
  await resize(tab, 320, fold);
  await evaluate(tab, "window.scrollTo(0, 0)");
  const [away, inView] = await evaluate(tab, stands);
  await rewritten(tab, (s) => (s.agents = []), async () => {
    const fits = await evaluate(tab, `(() => {
      const { top, bottom } = document.querySelector("#agents > .empty").getBoundingClientRect();
      return top > -1 && bottom < innerHeight + 1 && scrollY === 0;
    })()`);
    check(away === last && !inView && fits, "the empty message fits where the last row did not");
  });
  check((await evaluate(tab, FOCUSED)) === last && (await evaluate(tab, "scrollY")) === 0, "the last row returns without pulling a reader away from the top");

  await rewritten(tab, (s) => (s.agents = []), async () => {
    await evaluate(tab, 'document.getElementById("help-head").focus({ preventScroll: true })');
    await click(tab, "#agents > .empty");
  });
  check((await evaluate(tab, FOCUSED)) === null, "clicking the empty message does not focus a returning agent");

  await resize(tab, 1366, 768);
  await evaluate(tab, `(() => {
    document.querySelector("#agents [data-row-id]").focus({ preventScroll: true });
    window.scrollTo(0, document.documentElement.scrollHeight);
  })()`);
  const [first, seen] = await evaluate(tab, stands);
  await rewritten(tab, (s) => (s.agents = []), async () => {});
  const left = await evaluate(tab, "document.documentElement.scrollHeight - innerHeight - scrollY");
  check(first !== null && !seen && (await evaluate(tab, FOCUSED)) === first && Math.abs(left) < 1, `a reader at the end stays there when the rows return (${left}px left)`);
  await resize(tab, 390, 844);
  await centerLast();
  await rewritten(tab, (s) => (s.agents = []), async () => {
    const start = await evaluate(tab, "scrollY");
    await evaluate(tab, "window.scrollTo(0, 0)");
    check(start > 0 && (await evaluate(tab, stands))[1], "scrolling to the top leaves the message in view");
  });
  check((await evaluate(tab, FOCUSED)) === last && (await evaluate(tab, "scrollY")) === 0, "a reader who scrolled up while the table was empty stays at the top");

  await resize(tab, 1440, 900);
  await onlyMatch();
  await evaluate(tab, `document.getElementById("help-head").focus()`);
  await rewritten(tab, idles, async () => {
    const none = await evaluate(tab, state);
    check(none === "help-head | scout working | 0 of 17 | 0 | 0", `another pane keeps the focus when the only match goes (${none})`);
  });
  const again = await evaluate(tab, state);
  check(again === "help-head | scout working | 1 of 17 + 2 parents | 3 | 1", `and when it is back (${again})`);
  await press(tab, "Escape");
  await click(tab, "#filter");
  await press(tab, "Escape");
  check((await evaluate(tab, state)).endsWith(" |  |  | 17 | 1") && (await evaluate(tab, FOCUSED)) !== null, "Escape after a click into the filter goes to a row");
  for (const [width, height] of [[1366, 768], [320, 640]]) {
    await resize(tab, width, height);
    // Most rows above the match come back while the keys are on it, in the
    // filter, or in a pane that was opened from it.
    for (const way of ["Escape", "/ Escape", "/ s Escape", "/ ×", "click Escape", "t / Escape t"]) {
      await evaluate(tab, `window.scrollTo(0, 0)`);
      await press(tab, "/");
      await type("antigravity");
      for (const key of ["Enter", "ArrowDown", "ArrowDown"]) await press(tab, key);
      const [row, seen] = await evaluate(tab, stands);
      for (const key of way.split(" ")) await (key === "×" ? click(tab, "#filter-clear") : key === "click" ? click(tab, "#filter") : press(tab, key));
      const [back, still] = await evaluate(tab, stands);
      const cleared = (await evaluate(tab, state)).endsWith(" |  |  | 17 | 1");
      await press(tab, "ArrowUp");
      const next = await evaluate(tab, FOCUSED);
      check(row === "agy-atlas-reviewer" && seen && cleared && back === row && still && next !== null && next !== row, `${width}px: ${way}: the keys go on in view from the match once the filter is cleared (${row}, ${back}, ${still}, ${next})`);
    }
  }
  for (const [width, height] of [[1440, 900], [390, 844], [320, 640]]) {
    await resize(tab, width, height);
    // From the page's start, and from its end.
    const y = await evaluate(tab, `window.scrollTo(0, ${width === 390 ? 0 : "document.body.scrollHeight"}), scrollY`);
    await evaluate(tab, `document.querySelector('[data-row-id="${from}"]').focus({ preventScroll: true })`);
    await press(tab, "/");
    const seen = await evaluate(tab, `document.getElementById("filter-bar").getBoundingClientRect().top`);
    check(seen >= 2 && seen < height / 2, `${width}px: / brings the filter into view from ${y} px down (${seen.toFixed(1)})`);
    await tab.send("Input.insertText", { text: "11111111-2222-4333-8444-555555555555" });
    const sideways = await evaluate(tab, SIDEWAYS);
    check((await evaluate(tab, state)).includes(" | 0 of 17 | 0") && sideways === "", `${width}px: a long filter without a match scrolls nothing sideways (${sideways})`);
    await evaluate(tab, `document.getElementById("filter").select()`);
    await type("scout");
    const room = await evaluate(tab, `[document.getElementById("filter-bar").getBoundingClientRect().top, innerHeight - document.querySelector('[data-row-id="claude-ttam-ui-scout"]').getBoundingClientRect().bottom]`);
    check(Math.min(...room) >= 2, `${width}px: the filter and what it finds are in view (${room.map((n) => n.toFixed(1)).join(", ")})`);
    const bar = await evaluate(tab, `(() => { const bar = document.getElementById("filter-bar"); return [bar.scrollWidth - bar.clientWidth, document.documentElement.scrollWidth - innerWidth, document.getElementById("filter").clientWidth / ${CELL}]; })()`);
    check(bar[0] <= 0 && bar[1] <= 0 && bar[2] >= 5, `${width}px: the filter, its count and its button fit (${bar.map((n) => n.toFixed(1)).join(", ")})`);
    if (dir !== undefined) await capture(tab, join(dir, `web-dark-${width}x${height}-filter.png`));
    await click(tab, "#filter-clear");
    const [back, still] = await evaluate(tab, stands);
    check((await evaluate(tab, state)) === `${from} |  |  | 17 | 1` && still, `${width}px: the button clears it and goes back to the row (${back}, ${still})`);
  }
  await resize(tab, 1440, 900);
}

/** The lines of TIMELINE and PAUSES, each of which leads to its session; shots with `dir`. @param {any} tab @param {string} [dir] */
async function linesByKey(tab, dir) {
  // The line or the row with the focus, and whether it is in view.
  const stands = `(() => { const at = document.activeElement, { top, bottom } = (at.closest("tr") ?? at).getBoundingClientRect(); return [at.id || at.dataset.rowId, top > -1 && bottom < innerHeight + 1]; })()`;
  const same = (/** @type {any} */ a, /** @type {any} */ b) => JSON.stringify(a) === JSON.stringify(b);
  for (const [width, height] of [[1440, 900], [320, 640]]) {
    await resize(tab, width, height);
    for (const [key, name] of [["t", "timeline"], ["W", "pauses"]]) {
      const from = "claude-notes";
      await evaluate(tab, `window.scrollTo(0, 0), document.querySelector('[data-row-id="${from}"]').focus()`);
      await press(tab, key);
      const lines = await evaluate(tab, `[...document.querySelectorAll("#${name} .leads")].map((button) => [button.id, button.dataset.row])`);
      for (const [first, line] of [["End", lines.at(-1)], ["Home", lines[0]]]) {
        await press(tab, first);
        const to = await evaluate(tab, stands);
        check(same(to, [line[0], true]), `${width}px: ${first} goes there at once in ${name} (${to.join(", ")})`);
        await press(tab, key);
        await press(tab, key);
      }
      for (let n = 0; n < 3; n += 1) await press(tab, "ArrowDown");
      const at = await evaluate(tab, stands);
      check(lines.length > 3 && same(at, [lines[2][0], true]), `${width}px: the arrow keys go along the lines of ${name} (${at.join(", ")})`);
      if (dir !== undefined) await capture(tab, join(dir, `web-dark-${width}x${height}-${name}-line.png`));
      const [id, row] = lines[2];
      const renamed = (/** @type {any} */ s) => s.agents.forEach((/** @type {any} */ agent) => (agent.name += " anew"));
      await rewritten(tab, renamed, async () => {
        const now = await evaluate(tab, stands);
        check(same(now, [id, true]) && (await evaluate(tab, "document.activeElement.textContent")).endsWith(" anew"), `${width}px: a line of ${name} that is written anew keeps the focus (${now.join(", ")})`);
      });
      const gone = (/** @type {any} */ s) => (s.agents = s.agents.filter((/** @type {any} */ agent) => agent.row_id !== row));
      const next = lines.slice(3).find((/** @type {any} */ line) => line[1] !== row);
      await rewritten(tab, gone, async () => {
        const now = await evaluate(tab, stands);
        check(same(now, [next[0], true]), `${width}px: the focus goes on to the next line of ${name} when its own is gone (${now.join(", ")})`);
      });
      await press(tab, "/");
      await press(tab, "z");
      await press(tab, "Escape");
      await press(tab, key);
      await press(tab, key);
      await press(tab, "ArrowDown");
      await press(tab, "Escape");
      const back = await evaluate(tab, stands);
      check(same(back, [from, true]), `${width}px: Escape goes back from a line of ${name} (${back.join(", ")})`);
      await evaluate(tab, "document.activeElement.blur(), window.scrollTo(0, 0)");
      await press(tab, key);
      for (let n = 0; n < 3; n += 1) await press(tab, "ArrowDown");
      await press(tab, "Enter");
      const chosen = await evaluate(tab, `document.querySelector("#agents [data-chosen]")?.dataset.rowId ?? null`);
      const led = await evaluate(tab, stands);
      const open = await evaluate(tab, `document.getElementById("${name}").checkVisibility()`);
      check(chosen === row && same(led, [row, true]) && open && (await evaluate(tab, DETAILS)) !== null, `${width}px: Enter on a line of ${name} goes to its session with its DETAILS (${chosen}, ${led.join(", ")})`);
      await press(tab, key);
      const again = await evaluate(tab, stands);
      check(same(again, [id, true]), `${width}px: ${key} goes back from it to the line of ${name} (${again.join(", ")})`);
      await press(tab, "Escape");
      const closed = [await evaluate(tab, stands), await evaluate(tab, `document.getElementById("${name}").checkVisibility()`), (await evaluate(tab, DETAILS)) !== null];
      check(same(closed, [[row, true], false, true]), `${width}px: and Escape from there to the session (${closed.join(", ")})`);
      await press(tab, "Escape");
      check((await evaluate(tab, DETAILS)) === null, `${width}px: where Escape closes DETAILS`);
      await press(tab, key);
      let answers = 0;
      const changing = (/** @type {any} */ s) => {
        answers += 1;
        for (const agent of s.agents) agent.name += ` #${answers}`;
      };
      const line = `#${name} tr:has([id="${lines[1][0]}"])`;
      const label = `document.getElementById(${JSON.stringify(lines[1][0])})?.textContent`;
      let beforePress = 0;
      const hold = async () => {
        beforePress = answers;
        const text = await evaluate(tab, label);
        await Promise.all([sleep(1200), renewed(tab, true)]);
        check(answers > beforePress && text && (await evaluate(tab, label)) === text, `${width}px: ${name} keeps the pressed line while a new answer arrives`);
      };
      const updated = async () => Number((await evaluate(tab, DETAILS))?.match(/ #(\d+)$/)?.[1]) > beforePress;
      await rewritten(tab, changing, async () => {
        await click(tab, line, hold);
        const clicked = await evaluate(tab, `document.querySelector("#agents [data-chosen]:focus")?.dataset.rowId ?? null`);
        check(clicked === lines[1][1] && (await updated()), `${width}px: a click on a line of ${name} chooses its session with the new DETAILS (${clicked})`);
        await press(tab, "Escape");
        const left = await evaluate(tab, stands);
        check(same(left, [lines[1][1], true]), `${width}px: and Escape goes on from its row (${left.join(", ")})`);
        await evaluate(tab, `document.getElementById(${JSON.stringify(lines[1][0])}).focus()`);
        await press(tab, " ", hold);
        const spaced = await evaluate(tab, stands);
        check(same(spaced, [lines[1][1], true]) && (await updated()), `${width}px: and so does the Space key (${spaced.join(", ")})`);
      });
      await press(tab, "Escape");
      await press(tab, key);
      await press(tab, key);
    }
  }
  for (const [width, height] of [[1440, 900], [1280, 720], [820, 1180], [390, 844], [320, 640]]) {
    await resize(tab, width, height);
    for (const [key, name] of [["t", "timeline"], ["W", "pauses"]]) {
      await press(tab, key);
      const lines = await evaluate(tab, `[...document.querySelectorAll("#${name} .leads")].map((button) => button.id)`);
      for (const line of [lines[0], lines.at(-1)]) {
        await click(tab, `#${name} tr:has([id="${line}"])`);
        const clicked = await evaluate(tab, IN_WINDOW);
        check(clicked.high ? clicked.start && clicked.parts[0] && clicked.parts[1] : clicked.parts.every(Boolean), `${width}x${height}: a click on a line of ${name} shows ${clicked.high ? "the start" : "all"} of DETAILS (${clicked.parts.join(", ")}; the row ${clicked.row})`);
        await evaluate(tab, `document.getElementById(${JSON.stringify(line)}).focus()`);
        await press(tab, "Enter");
        const entered = await evaluate(tab, IN_WINDOW);
        check(entered.row && (entered.top || entered.parts.every(Boolean)), `${width}x${height}: Enter shows its row and as much of DETAILS as there is room for (${entered.parts.join(", ")})`);
      }
      await press(tab, key);
      await press(tab, key);
    }
  }
  // A summary stays in the document even when its pane disappears.
  await evaluate(tab, 'document.getElementById("timeline-head").focus()');
  await rewritten(tab, (s) => (s.agents = []), async () => {
    check(same(await evaluate(tab, stands), ["filter", true]), "the filter takes the focus when the last session leaves TIMELINE");
  });
  check(same(await evaluate(tab, stands), ["filter", true]), "TIMELINE returning leaves the filter in view");
  // Put the fold just above the bottom of the filter. It fits at the top
  // of the page only while the sessions are gone.
  const bottom = await evaluate(tab, 'document.getElementById("filter").getBoundingClientRect().bottom + scrollY');
  await resize(tab, 320, Math.round(bottom) - 10);
  await evaluate(tab, 'document.getElementById("timeline-head").focus(); window.scrollTo(0, 0)');
  const away = await evaluate(tab, stands);
  await rewritten(tab, (s) => (s.agents = []), async () => {
    check(same(away, ["timeline-head", false]) && (await evaluate(tab, 'document.activeElement.id === "filter" && scrollY === 0')), "losing TIMELINE leaves a reader at the top of the page");
    // Losing the window's focus leaves the document's active element in place.
    await evaluate(tab, `document.activeElement.dispatchEvent(new FocusEvent("blur"));
      document.activeElement.dispatchEvent(new FocusEvent("focus"))`);
    check(await evaluate(tab, "scrollY === 0"), "returning to the tab keeps the reader at the top");
  });
  check(await evaluate(tab, 'document.activeElement.id === "filter" && scrollY === 0'), "returning sessions leave the reader there too");
  await tab.send("Input.insertText", { text: "scout" });
  check(same(await evaluate(tab, stands), ["filter", true]), "typing brings the filter back into view");
  await press(tab, "Escape");

  // A click can focus the pane itself, even if only its top is in view.
  await evaluate(tab, 'document.getElementById("timeline-details").open = true');
  await afterPaint(tab, "open TIMELINE");
  const frame = 'document.getElementById("timeline-pane")';
  await evaluate(tab, `${frame}.focus(); ${frame}.scrollIntoView(); scrollBy(0, 60 - innerHeight)`);
  await rewritten(tab, (s) => (s.agents = []), async () => {
    check(same(await evaluate(tab, stands), ["filter", true]), "the filter takes the focus from a partly visible pane");
  });
  await resize(tab, 1440, 900);
  await evaluate(tab, `${frame}.focus(); ${frame}.scrollIntoView({block:"end"}); scrollBy(0, 4)`);
  const title = `${frame}.getBoundingClientRect().top`;
  const top = await evaluate(tab, title);
  await rewritten(tab, (s) => {
    const agent = s.agents.find((/** @type {any} */ a) => a.row_id === "claude-dev-72");
    s.agents.push({ ...agent, row_id: "extra", conversation: { ...agent.conversation, session_id: "extra" } });
  }, async () => {
    check(Math.abs((await evaluate(tab, title)) - top) <= 1, "a growing TIMELINE keeps its title in place");
  });

  // While HELP is open the line below it may be replaced, removed or hidden.
  await resize(tab, 320, 640);
  await evaluate(tab, 'document.getElementById("timeline-head").focus()');
  await press(tab, "End");
  const [line, row] = await evaluate(tab, "[document.activeElement.id, document.activeElement.dataset.row]");
  await press(tab, "?");
  await rewritten(tab, (s) => s.agents.forEach((/** @type {any} */ a) => (a.name += " anew")), async () => {
    await press(tab, "Escape");
    check(row && same(await evaluate(tab, stands), [line, true]), "Escape returns from HELP to a renamed TIMELINE line");
  });
  await press(tab, "?");
  await rewritten(tab, (s) => (s.agents = s.agents.filter((/** @type {any} */ a) => a.row_id !== row)), async () => {
    await press(tab, "?");
    check(same(await evaluate(tab, stands), ["timeline-head", true]), "? returns to the TIMELINE title when just that line is gone");
  });
  await evaluate(tab, 'document.getElementById("timeline-head").focus()');
  await press(tab, "?");
  await rewritten(tab, (s) => (s.agents = []), async () => {
    await press(tab, "Escape");
    check(same(await evaluate(tab, stands), ["filter", true]), "Escape returns from HELP to the filter when TIMELINE is gone");
  });
  await evaluate(tab, 'document.getElementById("timeline-head").focus(); window.scrollTo(0, 0)');
  await press(tab, "?");
  await rewritten(tab, (s) => (s.agents = []), async () => {
    await press(tab, "?");
    check(await evaluate(tab, 'document.activeElement.id === "filter" && scrollY === 0'), "? returns to the reader's place above the missing pane");
  });
  await resize(tab, 1440, 900);
  await evaluate(tab, 'document.getElementById("timeline-details").open = false');
}

/** The lines of EVENTS that lead to a session, which no key opens; shots with `dir`. @param {any} tab @param {string} [dir] */
async function eventLines(tab, dir) {
  const stands = `(() => { const at = document.activeElement, { top, bottom } = (at.closest("li") ?? at).getBoundingClientRect(); return [at.id || at.dataset.rowId, top > -1 && bottom < innerHeight + 1].join(" "); })()`;
  const chosen = `document.querySelector("#agents [data-chosen]")?.dataset.rowId ?? null`;
  for (const [width, height] of [[1440, 900], [390, 844]]) {
    await resize(tab, width, height);
    const lines = await evaluate(tab, `[...document.querySelectorAll("#events .leads")].map((button) => [button.id, button.dataset.row])`);
    const [first, second] = lines;
    const last = JSON.stringify(lines.at(-1)[0]);
    // Round here. DevTools omits the value for a result of negative zero.
    const room = Math.round(await evaluate(tab, `(() => { const line = document.getElementById(${last}); line.focus(); line.scrollIntoView({ block: "end" }); return innerHeight - line.getBoundingClientRect().bottom; })()`));
    let count = 4;
    const newer = (/** @type {any} */ s) => s.events.unshift(...s.agents.slice(0, count).map((/** @type {any} */ agent) => ({
      at_ms: s.captured_at_ms - 1000, kind: "started", provider: agent.provider, home_id: agent.home_id,
      row_id: agent.row_id, name: agent.name, model: agent.model, effort: agent.effort, waiting_for: null, failure: null,
    })));
    await rewritten(tab, newer, async () => {
      check(room < 40 && (await evaluate(tab, stands)) === `${lines.at(-1)[0]} true`, `${width}px: newer events do not push the line that has the focus out of the window (${room} px above its end)`);
      const shown = await evaluate(tab, `document.querySelectorAll("#events li").length`);
      count += 1;
      await renewed(tab);
      const more = (await evaluate(tab, `document.querySelectorAll("#events li").length`)) - shown;
      check(more === 1 && (await evaluate(tab, stands)) === `${lines.at(-1)[0]} true`, `${width}px: nor does one more event cut it off (${more} more)`);
      await evaluate(tab, "scrollTo(0, 0)");
      await renewed(tab);
      check((await evaluate(tab, "scrollY")) === 0, `${width}px: nor does it come back once it is scrolled away`);
    });
    await evaluate(tab, `document.getElementById(${JSON.stringify(first[0])}).focus()`);
    await press(tab, "ArrowDown");
    check((await evaluate(tab, stands)) === `${second[0]} true`, `${width}px: the arrow keys go along the lines of EVENTS (${lines.length})`);
    if (dir !== undefined) await capture(tab, join(dir, `web-dark-${width}x${height}-events-line.png`));
    await rewritten(tab, (s) => s.events.forEach((/** @type {any} */ event) => (event.name += " anew")), async () => {
      const text = await evaluate(tab, "document.activeElement.textContent");
      check((await evaluate(tab, stands)) === `${second[0]} true` && text.includes(" anew"), `${width}px: a line of EVENTS that is written anew keeps the focus (${text})`);
    });
    const next = lines.slice(2).find((/** @type {any} */ line) => line[1] !== second[1]);
    const gone = (/** @type {any} */ s) => (s.agents = s.agents.filter((/** @type {any} */ agent) => agent.row_id !== second[1]));
    await rewritten(tab, gone, async () => {
      check((await evaluate(tab, stands)) === `${next[0]} true`, `${width}px: the focus goes on to the next line of EVENTS when its session ended`);
    });
    await press(tab, "Enter");
    const led = [await evaluate(tab, stands), await evaluate(tab, chosen)];
    check(led[0] === `${next[1]} true` && led[1] === next[1], `${width}px: Enter on a line of EVENTS goes to its session (${led.join(", ")})`);
    const nth = await evaluate(tab, `[...document.querySelectorAll("#events li")].findIndex((line) => line.querySelector(".leads")) + 1`);
    await click(tab, `#events li:nth-child(${nth})`);
    check((await evaluate(tab, chosen)) === first[1], `${width}px: and a click on one chooses its session (${await evaluate(tab, chosen)})`);
    await press(tab, "Escape");
    const ended = await evaluate(tab, `[...document.querySelectorAll("#events li")].filter((line) => line.textContent.endsWith(" ended")).every((line) => line.querySelector("button") === null)`);
    check(ended, `${width}px: an event of a session that ended leads nowhere`);
    if (width === 390) {
      await evaluate(tab, `document.getElementById(${JSON.stringify(second[0])}).focus()`);
      await press(tab, "?");
      await rewritten(tab, gone, async () => {
        await press(tab, "Escape");
        check((await evaluate(tab, stands)) === `${next[0]} true`, "HELP returns to the next EVENTS link when just the focused link is gone");
      });
    }
  }
  await evaluate(tab, 'document.querySelector("#events .leads").focus()');
  await rewritten(tab, (s) => (s.agents = []), async () => {
    check((await evaluate(tab, stands)) === "filter true", "the filter takes the focus when the last link leaves EVENTS");
  });
  await evaluate(tab, 'document.querySelector("#events .leads").focus()');
  await press(tab, "?");
  await rewritten(tab, (s) => (s.agents = []), async () => {
    await press(tab, "?");
    check((await evaluate(tab, stands)) === "filter true", "HELP returns to the filter when no EVENTS link remains");
  });
}

/** What is in the window after a click, `w`, Enter and Escape: DETAILS and the row it belongs to. @param {any} tab */
async function inWindow(tab) {
  for (const [width, height] of [[1440, 900], [1366, 768], [1280, 720], [1024, 768], [820, 1180], [390, 844], [320, 640]]) {
    const at = `${width}x${height}`;
    const details = async (/** @type {string} */ what) => {
      const { parts, high, start } = await evaluate(tab, IN_WINDOW);
      check(parts.length === 5 && (high ? start && parts[0] && parts[1] : parts.every(Boolean)), `${at}: ${what} shows ${high ? "the start" : "all"} of DETAILS (${parts.join(", ")})`);
    };
    await resize(tab, width, height);
    await evaluate(tab, "window.scrollTo(0, 0)");
    await click(tab, '[data-row-id="claude-ttam-ui"]');
    await details("a click");
    await evaluate(tab, `scrollBy(0, document.querySelector("#details > :last-child").getBoundingClientRect().top - 6)`);
    for (const what of ["w from LAST HOUR", "w", "w after the last one"]) {
      await press(tab, "w");
      await details(what);
    }
    await press(tab, "Escape");
    const left = await evaluate(tab, IN_WINDOW);
    check(left.row && (await evaluate(tab, DETAILS)) === null, `${at}: Escape shows the row that has the focus`);
    for (const key of ["Home", "End"]) {
      await press(tab, key);
      await press(tab, "Enter");
      const { row, top, parts } = await evaluate(tab, IN_WINDOW);
      check(row && (top || parts.every(Boolean)), `${at}: ${key} Enter shows the row and as much of DETAILS as there is room for (${parts.join(", ")})`);
      await press(tab, "Escape");
    }
  }
  await resize(tab, 1440, 900);
}

/** Choosing a row by keys and by pointer, and what it shows; shots with `dir`. */
async function choose(tab, dir) {
  await resize(tab, 1440, 900);
  const rows = await evaluate(tab, `[...document.querySelectorAll("#agents [data-row-id]")].map((row) => [row.dataset.rowId, row.querySelector(".c-agent")?.title ?? ""])`);
  const [fourth, title] = rows[3];
  // A subagent's AGENT cell names its kind before its name.
  const name = title.split(" · ").at(-1);
  // PLAN's blocks come first, a button each.
  await evaluate(tab, `document.querySelector("#plan .block:last-child .b-head").focus(), window.scrollTo(0, 0)`);
  await press(tab, "Tab");
  const stop = await evaluate(tab, "document.activeElement?.id");
  await press(tab, "Tab");
  check(stop === "filter" && (await evaluate(tab, FOCUSED)) === rows[0][0], `Tab from PLAN's last block goes to the filter and then to the first row (${stop}, ${await evaluate(tab, FOCUSED)})`);
  for (let n = 0; n < 3; n += 1) await press(tab, "ArrowDown");
  await press(tab, "Enter");
  const shown = await evaluate(tab, DETAILS);
  check(shown === `DETAILS · ${name}`, `Down three times and Enter: DETAILS names row 4 (${shown})`);
  check((await evaluate(tab, `document.querySelector('[data-row-id="${fourth}"]').getAttribute("aria-selected")`)) === "true", "and the row is selected for a screen reader");
  await sleep(1200);
  check((await evaluate(tab, DETAILS)) === shown && (await evaluate(tab, FOCUSED)) === fourth, "a refresh keeps the choice and the focus");
  if (dir !== undefined) {
    await capture(tab, join(dir, "web-dark-1440x900-chosen.png"));
    await evaluate(tab, `document.getElementById("details-pane").scrollIntoView({ block: "nearest" })`);
    await capture(tab, join(dir, "web-dark-1440x900-details.png"));
    await tab.send("Emulation.setEmulatedMedia", { features: [{ name: "forced-colors", value: "active" }] });
    await sleep(300);
    await capture(tab, join(dir, "web-forced-1440x900-chosen.png"));
    await tab.send("Emulation.setEmulatedMedia", { features: [] });
    await evaluate(tab, `window.scrollTo(0, 0)`);
  }
  await press(tab, "Enter");
  check((await evaluate(tab, DETAILS)) === null && (await evaluate(tab, FOCUSED)) === fourth, "Enter again closes DETAILS and the focus stays on row 4");
  await press(tab, "Enter");
  await press(tab, "Escape");
  check((await evaluate(tab, DETAILS)) === null && (await evaluate(tab, FOCUSED)) === fourth, "Escape closes DETAILS and the focus stays on row 4");
  const waits = `(() => { const row = document.activeElement.closest("[data-row-id]"); return row?.dataset.state === "waiting" && "chosen" in row.dataset ? row.dataset.rowId : null; })()`;
  await press(tab, "w");
  const first = await evaluate(tab, waits);
  await press(tab, "w");
  const other = await evaluate(tab, waits);
  await press(tab, "w");
  check(first !== null && other !== null && other !== first && (await evaluate(tab, waits)) === first, "w goes from one waiting session to the next and round again, with DETAILS");
  const notice = `document.getElementById("notice").textContent`;
  await rewritten(tab, (s) => s.agents.forEach((/** @type {any} */ agent) => (agent.activity = "idle")), async () => {
    await press(tab, "w");
    check((await evaluate(tab, notice)) === "No session is shown waiting or failed.", "w says so where no session waits or failed");
  });
  check((await evaluate(tab, notice)) === "", "and no longer once one does");
  await press(tab, "Escape");
  await inWindow(tab);
  await helpByKey(tab, rows.map(([id]) => id), dir);
  await resize(tab, 390, 844);
  const second = rows[1][0];
  await click(tab, `[data-row-id="${second}"]`);
  check((await evaluate(tab, DETAILS)) !== null && (await evaluate(tab, `document.querySelector('[data-row-id="${second}"]').dataset.chosen`)) === "", "a tap chooses a row at a phone's width");
  if (dir !== undefined) {
    await capture(tab, join(dir, "web-dark-390x844-tapped.png"));
    await capture(tab, join(dir, "web-dark-390x844-tapped-page.png"), true);
    await tab.send("Emulation.setEmulatedMedia", { features: [{ name: "forced-colors", value: "active" }] });
    await sleep(300);
    // A shot beyond the viewport drops the emulated media, so this one is the viewport's.
    await capture(tab, join(dir, "web-forced-390x844-tapped.png"));
    await tab.send("Emulation.setEmulatedMedia", { features: [] });
  }
  await click(tab, `[data-row-id="${second}"]`);
  check((await evaluate(tab, DETAILS)) === null, "and tapping it again lets it go");

  const [left, right, y] = await evaluate(tab, `(() => {
    const cell = document.querySelector('[data-row-id="${second}"] .c-agent');
    cell.scrollIntoView({ block: "center" });
    const box = cell.getBoundingClientRect();
    return [box.left + 1, box.right - 1, box.top + box.height / 2];
  })()`);
  await drag(tab, left, right, y);
  const copied = await evaluate(tab, "getSelection().toString().trim()");
  check(copied !== "" && (await evaluate(tab, DETAILS)) === null, "dragging over an agent name selects text without opening DETAILS");
  await click(tab, `[data-row-id="${second}"] .c-agent`);
  check((await evaluate(tab, DETAILS)) !== null, "one click after the drag still opens DETAILS");
  await evaluate(tab, "getSelection().removeAllRanges()");
  await press(tab, "Escape");

  await tab.send("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 1 });
  try {
    const [x, y, marked] = await evaluate(tab, `(() => {
      const cell = document.querySelector('[data-row-id="${second}"] .c-agent');
      cell.scrollIntoView({ block: "center" });
      const selection = getSelection();
      selection.selectAllChildren(cell);
      const box = selection.getRangeAt(0).getBoundingClientRect();
      return [box.left + box.width / 2, box.top + box.height / 2, !selection.isCollapsed];
    })()`);
    const closed = (await evaluate(tab, DETAILS)) === null;
    await tab.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x, y, id: 1 }] });
    await tab.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    const tapped = await waitFor(tab, 'document.querySelector("#agents [data-chosen]")?.dataset.rowId ?? null', LIVE_MS);
    check(closed && marked && tapped === second && (await evaluate(tab, DETAILS)) !== null, "one tap on selected text opens DETAILS for that agent");
  } finally {
    await tab.send("Emulation.setTouchEmulationEnabled", { enabled: false });
    await evaluate(tab, "getSelection().removeAllRanges()");
  }
  await press(tab, "Escape");

  await resize(tab, 390, 844, 2);
  const [start, middle] = await evaluate(tab, `(() => {
    const cell = document.querySelector('[data-row-id="${second}"] .c-agent');
    cell.scrollIntoView({ block: "center" });
    const text = document.createRange();
    text.selectNodeContents(cell);
    const box = text.getBoundingClientRect();
    // Cross the middle of the first character, starting between whole CSS pixels.
    return [Math.floor(box.left) + 6.5, Math.floor(box.top + box.height / 2) + 0.5];
  })()`);
  await drag(tab, start, start - 4, middle);
  const letter = await evaluate(tab, "!getSelection().isCollapsed");
  check(letter && (await evaluate(tab, DETAILS)) !== null, "a four-pixel slip to the left on a scaled display opens DETAILS even when it selects a letter");
  await evaluate(tab, "getSelection().removeAllRanges()");
  await press(tab, "Escape");
  await tab.send("Emulation.clearDeviceMetricsOverride");
}

/**
 * The page ticks every second even when an answer never reaches it. Only a
 * different snapshot changes the capture time. A press holds that change back
 * for up to three seconds (PRESS_MS in app.js), so wait less for a reply
 * there and check its contents on release.
 * @param {any} tab @param {boolean} [pressed]
 */
async function renewed(tab, pressed = false) {
  const within = pressed ? 2400 : LIVE_MS;
  const since = await evaluate(tab, `(() => {
    if (window.smokeCaptured === undefined) {
      window.smokeCaptured = 0;
      const observer = new MutationObserver(() => { window.smokeCaptured = performance.now(); });
      observer.observe(document.getElementById("captured"), { childList: true });
    }
    return performance.now();
  })()`);
  const ready = await waitFor(tab, `(() => {
    const reply = performance.getEntriesByName(location.origin + "/api/snapshot", "resource").at(-1);
    if (!(reply?.startTime > ${since} && reply.responseStatus === 200)) return null;
    const drawn = window.smokeCaptured >= reply.responseEnd && document.getElementById("status").dataset.status === "live";
    return ${pressed} || drawn || null;
  })()`, within);
  if (!ready) throw new Error(`${tab.name}: no new snapshot${pressed ? " during the press" : " drawn"} within ${within} ms`);
  await afterPaint(tab, "a snapshot");
}

/**
 * Runs `run` while every snapshot answer is changed by `change`, from the
 * first answer that was; the answers go back to the demo's after.
 * @param {any} tab @param {(snapshot: any) => void} change @param {() => Promise<void>} run
 */
async function rewritten(tab, change, run) {
  let changed = false;
  tab.rewrite = (/** @type {any} */ snapshot) => {
    change(snapshot);
    changed = true;
  };
  await tab.send("Fetch.enable", { patterns: [{ urlPattern: "*/api/snapshot", requestStage: "Response" }] });
  try {
    await renewed(tab);
    if (!changed) throw new Error(`${tab.name}: the snapshot was not rewritten`);
    await run();
  } finally {
    tab.rewrite = null;
    await Promise.all(tab.rewriting);
    await tab.send("Fetch.disable");
  }
  await renewed(tab);
}

/** `text` repeated to `length` characters. @param {string} text @param {number} length */
const long = (text, length) => text.repeat(Math.ceil(length / text.length)).slice(0, length);
/** The longest label a home may have: 64 ASCII letters, digits, dots, underscores or hyphens. */
const LONG_LABEL = long("a-long-home-label.", 64);

/** The demo with the longest value of every text a user, an agent or a provider controls. @param {any} s */
function longest(s) {
  for (const agent of s.agents) {
    agent.name = long("A session someone named at great length, ", 240);
    agent.project = `/home/demo/${long("a-directory-with-a-long-name/", 220)}end`;
    if (agent.worktree_of !== null) agent.worktree_of = agent.project;
    if (agent.branch !== null) agent.branch = long("a-branch-with-a-long-name/", 120);
    agent.model = long("a-model-with-a-very-long-identifier-", 120);
    agent.effort = long("effort", 40);
    if (agent.surface !== null) agent.surface = long("a-surface-name-", 60);
    if (agent.last_tool !== null) agent.last_tool = long("a_tool_with_a_long_name_", 120);
  }
  const work = s.homes.find((/** @type {any} */ h) => h.provider === "codex" && h.label === "codex-work");
  if (work !== undefined) work.label = LONG_LABEL;
  for (const agent of s.agents) if (agent.home_id === work?.id) agent.profile = LONG_LABEL;
  for (const account of s.account_usage) if (account.home_id === work?.id) account.profile = LONG_LABEL;
  for (const account of s.account_usage) for (const window of account.windows) if (window.scope !== null) window.scope = long("A model family with a long name ", 90);
  for (const event of s.events) event.name = long("A session with a long name ", 300);
  for (const helper of s.helpers) {
    helper.label = long("A helper process with a long label ", 120);
    helper.detail = long("what the helper does, at length; ", 240);
  }
  for (const note of s.diagnostics) {
    note.source = long("a-source-", 60);
    note.message = long("A coverage note that goes on and on. ", 300);
  }
  s.host = long("a-host-name-", 200);
}

/** The page and every element in it that scrolls sideways, and every pane or line of the header that leaves the page. Text a cell clips is neither. */
const SIDEWAYS = `[document.documentElement, ...document.querySelectorAll("main *, header *")].filter((e) => {
  const style = getComputedStyle(e);
  const scrolls = (style.overflowX === "auto" || style.overflowX === "scroll" || e === document.documentElement) && e.scrollWidth > e.clientWidth + 1;
  const part = e.matches("main > *, header > *, .pane > *, .pane > * > *");
  const out = part && e.checkVisibility() && e.getBoundingClientRect().right > document.documentElement.clientWidth + 1;
  return scrolls || out;
}).slice(0, 6).map((e) => e.tagName + "#" + e.id + "." + e.className).join(" | ")`;

/** PLAN's blocks: how many there are, in how many columns, and any wider than its track. */
const PLAN_BLOCKS = `(() => {
  const plan = document.getElementById("plan");
  if (!plan.checkVisibility()) return "hidden";
  const blocks = [...plan.children];
  const columns = new Set(blocks.map((b) => Math.round(b.getBoundingClientRect().left))).size;
  const wide = blocks.filter((b) => b.scrollWidth > b.clientWidth + 1).map((b) => b.querySelector(".b-head").getAttribute("aria-label"));
  return blocks.length + " blocks in " + columns + " columns" + (wide.length > 0 ? "; wider than its track: " + wide.slice(0, 3).join(" | ") : "");
})()`;

/** Whether every limit line of PLAN shows its label whole. */
const LABELS = `(() => {
  const labels = [...document.querySelectorAll("#plan .b-label")];
  const cut = labels.filter((l) => l.scrollWidth > l.clientWidth || l.getBoundingClientRect().right > l.parentElement.getBoundingClientRect().right + 0.5).map((l) => l.textContent);
  return (cut.length === 0 ? "all whole" : "cut: " + cut.slice(0, 3).join(" | ")) + "; " + labels.length + " lines";
})()`;

/** Checks PLAN at the tab's width: a block per one of `accounts`, none wider than its track. @param {any} tab @param {number} accounts @param {string} at */
async function checkPlan(tab, accounts, at) {
  const plan = await evaluate(tab, PLAN_BLOCKS);
  check(plan.startsWith(`${accounts} blocks in `) && !plan.includes("wider"), `${at}: PLAN has a block per account, none wider than its track (${plan})`);
}

/** One character cell of the page's font, in px. */
const CELL = `(() => {
  const probe = document.createElement("span");
  probe.textContent = "0".repeat(10);
  probe.style.cssText = "position: absolute; visibility: hidden; white-space: pre";
  document.body.append(probe);
  const cell = probe.getBoundingClientRect().width / 10;
  probe.remove();
  return cell;
})()`;

/** Each AGENTS cell at least as wide as the narrowest the terminal gives its column. */
const AGENTS_ROOM = `(() => {
  const cell = ${CELL};
  const least = { agent: 16, project: 7, model: 5, last: 4, surface: 4 };
  const short = [];
  for (const [column, cells] of Object.entries(least)) {
    for (const c of document.querySelectorAll("#agents [data-row-id] .c-" + column)) {
      if (!c.checkVisibility()) continue;
      const inner = (c.getBoundingClientRect().width - parseFloat(getComputedStyle(c).paddingInlineStart)) / cell;
      if (inner < cells - 0.05) short.push(column + " " + inner.toFixed(1));
    }
  }
  return short.length === 0 ? "ok" : short.slice(0, 4).join(" | ");
})()`;

/** Of each branch in AGENTS whether it and its path are whole, and what is wrong with their places, if anything: the branch follows the path within the cell, and where one is cut they fill the cell, the cut one at least half of it. */
const BRANCHES = `(() => {
  const whole = (e) => e.scrollWidth <= e.clientWidth;
  return [...document.querySelectorAll("#agents .branch")].filter((e) => e.checkVisibility()).map((e) => {
    const path = e.previousElementSibling;
    const [cell, before, own] = [e.parentElement, path, e].map((box) => box.getBoundingClientRect());
    const room = cell.width - parseFloat(getComputedStyle(e.parentElement).paddingInlineStart);
    const placed = before.right <= own.left + 0.5 && own.right <= cell.right + 0.5 && Math.abs(before.top - own.top) < 1;
    const cut = [[path, before], [e, own]].filter(([part]) => !whole(part));
    const filled = cut.length === 0 || before.width + own.width >= room - 1;
    const wrong = !placed || !filled || cut.some(([, r]) => r.width < room / 2 - 0.5);
    const box = (r) => [r.left, r.right, r.top].map((n) => n.toFixed(1)).join(" ");
    return { whole: cut.length === 0, wrong: wrong ? "cell " + box(cell) + ", path " + box(before) + " for " + path.scrollWidth + ", branch " + box(own) + " for " + e.scrollWidth : "" };
  });
})()`;

/** PLAN at a desktop's and a phone's width; the page with the longest values, an unusable sign-in, the wrapped bar, a reordered refresh, and TIMELINE, PAUSES, PROJECTS, RESOURCES and HELPERS on a phone; shots with `dir`. */
async function changed(tab, dir) {
  const wrong = (/** @type {{ wrong: string }[]} */ found) => found.map((b) => b.wrong && `; ${b.wrong}`).join("");
  for (const [width, height] of [
    [1440, 900],
    [390, 844],
  ]) {
    await resize(tab, width, height);
    await checkPlan(tab, 4, `${width}px`);
  }
  const over = [];
  for (let width = 288; width <= 400; width += 8) {
    // Reading the layout does it anew: no wait.
    await emulate(tab, width, 844);
    const [laid, sideways] = await evaluate(tab, `[document.documentElement.clientWidth, ${SIDEWAYS}]`);
    if (laid !== width || sideways !== "") over.push(`${width}px, laid out in ${laid}: ${sideways}`);
  }
  check(over.length === 0, `288 to 400px: nothing scrolls sideways${over.length === 0 ? "" : ` (${over.join("; ")})`}`);
  await resize(tab, 390, 844);
  const labels = await evaluate(tab, LABELS);
  check(labels.startsWith("all whole"), `390px: every limit line shows its label whole (${labels})`);
  await rewritten(tab, longest, async () => {
    for (const [width, height] of [
      [1440, 900],
      [1024, 768],
      [390, 844],
    ]) {
      await resize(tab, width, height);
      const sideways = await evaluate(tab, SIDEWAYS);
      check(sideways === "", `${width}px with the longest values: nothing scrolls sideways${sideways === "" ? "" : ` (${sideways})`}`);
      await checkPlan(tab, 4, `${width}px with the longest values`);
      const agents = await evaluate(tab, AGENTS_ROOM);
      check(agents === "ok", `${width}px: no AGENTS cell is narrower than its column's least (${agents})`);
      const named = await evaluate(tab, `[...document.querySelectorAll("#plan .b-names")].some((n) => n.textContent.includes(${JSON.stringify(LONG_LABEL)}))`);
      check(named === true, `${width}px: a block's head shows the longest home label whole`);
      const titled = await evaluate(tab, `[...document.querySelectorAll("#plan .b-label[title]")].find((l) => l.textContent.endsWith(" · A") && l.title.startsWith("A model family"))?.title ?? null`);
      check(titled !== null, `${width}px: a scoped label names its scope whole in its title (${titled})`);
      if (dir !== undefined) {
        await capture(tab, join(dir, `web-dark-${width}x${height}-long.png`));
        if (width < 600) await capture(tab, join(dir, `web-dark-${width}x${height}-long-page.png`), true);
      }
    }
    await resize(tab, 1920, 1080);
    const marks = await evaluate(tab, BRANCHES);
    check(marks.length > 0 && marks.every((b) => b.wrong === "" && !b.whole), `1920px with the longest values: a path and its branch have half of their cell each (${marks.length}${wrong(marks)})`);
    // By 9 cells of each agents.js tells whether two sessions can look the same.
    await press(tab, "W");
    for (const [id, cells] of [["agents", 200], ["pauses", 150]]) {
      await resize(tab, 1920, 1080);
      const spare = await evaluate(tab, `document.getElementById("${id}").getBoundingClientRect().width - ${cells} * ${CELL}`);
      await resize(tab, 1920 - Math.floor(spare), 1080);
      const rooms = await evaluate(tab, `[...document.querySelectorAll("#${id} .c-project:not(.whole) > *")].filter((e) => e.checkVisibility() && e.parentElement.querySelector(".branch")).map((e) => e.getBoundingClientRect().width / ${CELL})`);
      check(rooms.length > 0 && Math.min(...rooms) >= 10, `${id} at ${cells} cells: a cut path and a cut branch have 9 cells and their … (${Math.min(...rooms).toFixed(1)})`);
    }
    await press(tab, "W");
  });

  const unusable = (/** @type {any} */ s) => {
    const [read, unread] = s.account_usage.filter((/** @type {any} */ a) => a.provider === "codex");
    read.status = { ...read.status, live: false, error: null, limited: null, refreshing: false, unusable_sign_in: "expired" };
    if (unread !== undefined) {
      unread.observed_at_ms = null;
      unread.windows = [];
      unread.status = { ...unread.status, live: false, error: null, limited: null, refreshing: false, credits: null, unavailable: "The sign-in names no account.", unusable_sign_in: "names_no_account" };
    }
  };
  await rewritten(tab, unusable, async () => {
    await resize(tab, 1440, 900);
    const heads = await evaluate(tab, `[...document.querySelectorAll("#plan .b-state")].map((c) => c.textContent).join(" | ")`);
    check(heads.includes("⊘ expired · cached ") && heads.includes("⊘ no account"), `a block's head says why a sign-in is not used (${heads})`);
    const reasons = await evaluate(tab, `[...document.querySelectorAll("#plan .b-reason")].map((c) => c.textContent).join(" | ")`);
    check(reasons.includes("sign-in names no account"), `a block's reason line says it (${reasons})`);
    if (dir !== undefined) await capture(tab, join(dir, "web-dark-1440x900-sign-in.png"));
  });

  await resize(tab, 390, 360);
  await evaluate(tab, `document.querySelector("#plan .b-head").focus()`);
  const visibleFilter = `(() => {
    const field = document.getElementById("filter");
    const box = field.getBoundingClientRect();
    return document.activeElement === field && box.top >= -1 && box.bottom <= innerHeight + 1;
  })()`;
  await rewritten(tab, (s) => { s.account_usage = []; }, async () => {
    // At the top the browser cannot hide a missed scroll by anchoring the filter.
    await evaluate(tab, "window.scrollTo(0, 0)");
    check(await evaluate(tab, `!document.querySelector("#plan .b-head") && ${visibleFilter}`), "when PLAN empties the filter has the focus in view");
  });
  check(await evaluate(tab, `document.querySelectorAll("#plan .b-head").length === 4 && ${visibleFilter}`), "returning PLAN readings keep the focused filter in view");
  await evaluate(tab, "document.activeElement.blur(); window.scrollTo(0, 0)");

  const items = `[...document.querySelectorAll("#bar .item")].filter((e) => e.checkVisibility()).map((e) => e.dataset.key).join(" ")`;
  const lines = `new Set([...document.querySelectorAll("#bar .item")].filter((e) => e.checkVisibility()).map((e) => Math.round(e.getBoundingClientRect().top))).size`;
  await resize(tab, 1440, 900);
  const wide = await evaluate(tab, items);
  check(["title", "load", "host", "status"].every((key) => wide.split(" ").includes(key)) && (await evaluate(tab, lines)) <= 2, `1440px: the bar shows every item on at most two lines (${await evaluate(tab, lines)}: ${wide})`);
  if (dir !== undefined) await capture(tab, join(dir, "web-dark-1440x900-bar.png"));
  await resize(tab, 390, 844);
  const phone = await evaluate(tab, items);
  check(["agents", "working", "subagents", "status"].every((key) => phone.split(" ").includes(key)) && !phone.includes("host") && (await evaluate(tab, lines)) <= 3, `390px: the bar keeps the counts and the clock on at most three lines (${await evaluate(tab, lines)}: ${phone})`);
  await resize(tab, 1920, 1080);
  note(`1920px: the bar on ${await evaluate(tab, lines)} line(s): ${await evaluate(tab, items)}`);
  const branches = await evaluate(tab, BRANCHES);
  const whole = branches.filter((b) => b.whole).length;
  check(whole > 0 && branches.every((b) => b.wrong === ""), `1920px: each branch follows its path within the cell (${whole} of ${branches.length} whole${wrong(branches)})`);

  const project = `[...document.querySelectorAll('[data-row-id="claude-ttam-ui"] .c-project > *')].filter((e) => e.checkVisibility()).map((e) => e.textContent.trim()).join(" ")`;
  const wideProject = await evaluate(tab, project);
  check(wideProject === "~/Projects/ttam feature/wide-layout", `1920px: a worktree goes by its repository and branch (${wideProject})`);

  // The keyboard's focus on a row that the next refresh moves to the top.
  await resize(tab, 1440, 900);
  const ownProject = await evaluate(tab, project);
  check(ownProject.includes("/worktrees/") && !ownProject.includes(" "), `1440px: without room for its branch, by its own folder (${ownProject})`);
  const moved = "claude-notes";
  await evaluate(tab, `document.querySelector('[data-row-id="${moved}"]').focus()`);
  const order = `[...document.querySelectorAll("#agents [data-row-id]")].map((row) => row.dataset.rowId).join(" ")`;
  const before = await evaluate(tab, order);
  const early = (/** @type {any} */ s) => {
    const row = s.agents.find((/** @type {any} */ a) => a.row_id === moved);
    if (row !== undefined) row.started_at_ms = 1_000_000_000_000;
  };
  await rewritten(tab, early, async () => {
    const after = await evaluate(tab, order);
    check(after !== before && after.startsWith(moved) && (await evaluate(tab, FOCUSED)) === moved, `a refresh that moves the focused row keeps its focus (${await evaluate(tab, FOCUSED)})`);
    if (dir !== undefined) await capture(tab, join(dir, "web-dark-1440x900-reordered.png"));
  });
  check((await evaluate(tab, FOCUSED)) === moved && (await evaluate(tab, order)) === before, "and so does the refresh that moves it back");
  await evaluate(tab, `document.activeElement?.blur()`);

  // TIMELINE opens and closes by its key. Each strip is whole beside its
  // totals, as long as the pane has room for, and a group's line leaves none
  // of a narrow pane's cells to columns that are not there.
  const open = `document.getElementById("timeline").checkVisibility()`;
  check(!(await evaluate(tab, open)) && (await evaluate(tab, `document.querySelectorAll("#timeline tr").length`)) === 0, "TIMELINE is only its title until it is asked for");
  await press(tab, "t");
  check((await evaluate(tab, open)) && (await evaluate(tab, `document.activeElement.id`)) === "timeline-head", "t opens TIMELINE with the focus on it");
  await press(tab, "t");
  check(!(await evaluate(tab, open)) && (await evaluate(tab, `document.activeElement === document.body`)), "and t closes it with the focus where it was");
  await press(tab, "t");
  const read = `[${open}, document.getElementById("help").checkVisibility(), document.activeElement.id, Math.round(scrollY)].join()`;
  const timeline = await evaluate(tab, read);
  await press(tab, "?");
  check((await evaluate(tab, read)).startsWith("true,true,help-head,"), "? opens HELP over it");
  await press(tab, "Escape");
  check((await evaluate(tab, read)) === timeline && timeline.startsWith("true,false,timeline-head,"), `and Escape goes back to it (${timeline}, ${await evaluate(tab, read)})`);
  const strips = `[...document.querySelectorAll("#timeline .t-row .t-strip")].map((c) => { const form = [...c.querySelectorAll(".long, .full, .short")].find((f) => f.checkVisibility()); return c.scrollWidth > c.clientWidth + 1 ? "cut" : form.textContent.length; })`;
  for (const [width, height, cells] of [
    [1440, 900, 100],
    [1024, 768, 60],
    [320, 640, 20],
    [390, 844, 20],
  ]) {
    await resize(tab, width, height);
    const spare = await evaluate(tab, `(() => { const end = (e) => e.getBoundingClientRect().right; const cells = [...document.querySelectorAll("#timeline .t-row > *")].filter((c) => c.checkVisibility()); return Math.round(end(document.getElementById("timeline")) - Math.max(...cells.map(end))); })()`);
    check(spare <= 1, `${width}px: TIMELINE's columns fill it (${spare} px left)`);
    const drawn = await evaluate(tab, strips);
    check(drawn.length > 0 && drawn.every((/** @type {any} */ n) => n === cells), `${width}px: TIMELINE draws each row's hour whole in ${cells} cells (${[...new Set(drawn)].join(" ")})`);
    const peaks = await evaluate(tab, `(() => {
      const strip = document.querySelector("#timeline .t-total .t-strip");
      const bars = [...strip.querySelectorAll(".work-minutes > span")].map((e) => e.getBoundingClientRect());
      const axis = [...document.querySelectorAll("#timeline .t-head .long, #timeline .t-head .full, #timeline .t-head .short")].find((e) => e.checkVisibility()).getBoundingClientRect();
      return bars.length === 60 && bars.every((bar) => bar.width > 0) &&
        Math.abs(bars[0].left - axis.left) <= 1 && Math.abs(bars.at(-1).right - axis.right) <= 1 && strip.scrollWidth <= strip.clientWidth + 1;
    })()`);
    check(peaks, `${width}px: TIMELINE's sixty work peaks line up with the hour`);
    if (dir !== undefined) {
      await evaluate(tab, `document.getElementById("timeline-pane").scrollIntoView()`);
      await capture(tab, join(dir, `web-dark-${width}x${height}-timeline.png`));
      await evaluate(tab, `window.scrollTo(0, 0)`);
    }
  }

  await tab.send("Emulation.setEmulatedMedia", { features: [{ name: "forced-colors", value: "active" }] });
  const ink = await evaluate(tab, `(() => {
    const bar = getComputedStyle(document.querySelector("#timeline .work-minutes > .r-green"));
    return bar.backgroundColor === bar.color && bar.backgroundColor !== "rgba(0, 0, 0, 0)";
  })()`);
  check(ink, "TIMELINE keeps the work bars visible in forced colors");
  await tab.send("Emulation.setEmulatedMedia", { features: [] });

  // PAUSES says how long anyone waited while it is closed. Open, it cuts only
  // a name or a project. A phone keeps the word beside each mark.
  const pauses = `document.getElementById("pauses").checkVisibility()`;
  const waited = await evaluate(tab, `document.getElementById("pauses-head").textContent`);
  check(!(await evaluate(tab, pauses)) && waited.startsWith("any session waiting "), `PAUSES is closed and says how long anyone waited (${waited})`);
  await press(tab, "W");
  check((await evaluate(tab, pauses)) && (await evaluate(tab, `document.activeElement.id`)) === "pauses-head", "W opens PAUSES with the focus on it");
  for (const [width, height, columns] of [
    [1440, 900, "time kind end agent now app host project"],
    [1024, 768, "time kind end agent now app host project"],
    [820, 1180, "time kind end agent now app host"],
    [390, 844, "time kind end agent"],
    [320, 640, "time kind end agent"],
  ]) {
    await resize(tab, width, height);
    const shown = await evaluate(tab, `(() => {
      const [head, ...rows] = [...document.querySelectorAll("#pauses tr")].map((row) => [...row.children].filter((cell) => cell.checkVisibility()));
      const id = (cell) => cell.classList[1].slice(2);
      const over = (cell) => id(cell) === "project" ? cell.lastElementChild.getBoundingClientRect().right > cell.getBoundingClientRect().right + 1 : cell.scrollWidth > cell.clientWidth + 1;
      const cut = [head, ...rows].flat().filter((cell) => id(cell) !== "agent" && over(cell)).map((cell) => cell.textContent);
      const panel = document.getElementById("pauses-pane").getBoundingClientRect();
      const chart = document.querySelector("#pauses-head .wait-chart").getBoundingClientRect();
      const bars = [...document.querySelectorAll(".wait-minutes > span")].map((cell) => cell.getBoundingClientRect());
      const peaks = bars.length === 60 && bars.every((bar) => bar.width > 0) && bars.at(-1).height > bars[0].height && chart.left >= panel.left && chart.right <= panel.right;
      const ch = document.getElementById("pauses").getBoundingClientRect().width;
      const labelled = [head, ...rows].every((row) => {
        const word = row.find((cell) => id(cell) === "kind")?.lastElementChild;
        return word?.textContent.trim().length > 1 && word.getBoundingClientRect().width > 1;
      });
      return { peaks, labelled, columns: head.map(id).join(" "), rows: rows.length, same: rows.every((row) => row.length === head.length), cut, name: head.find((cell) => id(cell) === "agent").getBoundingClientRect().width / ch };
    })()`);
    check(shown.peaks, `${width}px: PAUSES shows all sixty minutes and the latest peak`);
    check(shown.labelled, `${width}px: PAUSES shows the heading and a word beside each mark`);
    check(shown.columns === columns && shown.rows > 0 && shown.same, `${width}px: PAUSES has the columns there is room for (${shown.columns}; ${shown.rows} rows)`);
    check(shown.cut.length === 0 && shown.name > 0.15, `${width}px: PAUSES cuts none but a name or the start of a project (${shown.cut.join(", ")}; the name has ${Math.round(shown.name * 100)}%)`);
    if (dir !== undefined) {
      await evaluate(tab, `document.getElementById("pauses-pane").scrollIntoView()`);
      await capture(tab, join(dir, `web-dark-${width}x${height}-pauses.png`));
      await evaluate(tab, `window.scrollTo(0, 0)`);
    }
  }
  await resize(tab, 390, 844);
  await press(tab, "W");
  check(!(await evaluate(tab, pauses)), "and W closes it");
  // The browser opens it itself on a click, and the page then draws the rows.
  await click(tab, "#pauses-head");
  const listed = await evaluate(tab, `document.querySelectorAll("#pauses tr").length`);
  check((await evaluate(tab, pauses)) && listed > 1, `a click opens PAUSES with its rows (${listed} lines)`);
  await click(tab, "#pauses-head");

  // PROJECTS and RESOURCES each sum their lines up while they are closed. Open,
  // each has the columns that there is room for and cuts none but its last,
  // also with signs half a cell wider than the page's font has them, as another
  // font may draw them. A button in its first line sorts it and keeps the focus.
  for (const list of /** @type {const} */ ([
    {
      id: "projects",
      key: "P",
      sums: "11 projects · worked ",
      sort: "waited",
      rows: 11,
      sizes: [
        [1440, 900, "worked wrote waited share agents sessions folder", 20],
        [820, 1180, "worked wrote waited share agents sessions folder", 16],
        [390, 844, "worked wrote waited folder", 19],
        [320, 640, "worked wrote waited folder", 12],
      ],
    },
    {
      id: "resources",
      key: "R",
      sums: "all 10 hosts + 5 helpers · CPU ",
      sort: "cpu",
      rows: 15,
      sizes: [
        [1440, 900, "cpu mem share recent peak pid agents app name", 21],
        [820, 1180, "cpu mem share recent peak pid app name", 17],
        [390, 844, "cpu mem pid name", 22],
        [320, 640, "cpu mem name", 17],
      ],
    },
  ])) {
    const title = list.id.toUpperCase();
    const drawn = `document.getElementById("${list.id}").checkVisibility()`;
    const sums = await evaluate(tab, `document.getElementById("${list.id}-head").textContent`);
    check(!(await evaluate(tab, drawn)) && sums.startsWith(list.sums), `${title} is closed and sums its lines up (${sums})`);
    await press(tab, list.key);
    check((await evaluate(tab, drawn)) && (await evaluate(tab, `document.activeElement.id`)) === `${list.id}-head`, `${list.key} opens ${title} with the focus on it`);
    const lines = `[...document.querySelectorAll("#${list.id} [scope=row]")].map((name) => name.textContent).join(", ")`;
    const before = await evaluate(tab, lines);
    await click(tab, `#${list.id} [data-order="${list.sort}"]`);
    const heads = await evaluate(tab, `document.querySelector("#${list.id} [aria-sort]").textContent + " " + document.activeElement.textContent`);
    const sorted = `${list.sort.toUpperCase()}↓`;
    const moved = (await evaluate(tab, lines)) !== before;
    await press(tab, "Escape");
    check(heads === `${sorted} ${sorted}` && moved && !(await evaluate(tab, drawn)), `${sorted} sorts ${title} and keeps the focus, and Escape closes it (${heads}, ${moved})`);
    await press(tab, list.key);
    if (list.id === "projects") {
      // Read the sessions behind a project. Reordering the list changes its
      // rank but Escape still returns to that folder.
      await click(tab, '#projects [data-order="worked"]');
      await press(tab, "ArrowDown");
      const folder = `document.activeElement?.dataset.folder`;
      const first = await evaluate(tab, folder);
      check(first?.endsWith("/atlas"), "ArrowDown picks the first project");
      await press(tab, "Enter");
      const sessions = `document.querySelector("#projects caption")?.textContent.endsWith("/atlas") && document.querySelectorAll("#projects .u-name[scope=row]").length === 2`;
      check((await evaluate(tab, sessions)) && (await evaluate(tab, "document.activeElement.id")) === "all-projects", "Enter shows a project's live and ended sessions with a way back");
      await press(tab, "ArrowDown");
      const contributor = await evaluate(tab, "document.activeElement?.dataset.row");
      check(!!contributor && (await evaluate(tab, 'document.querySelectorAll("#projects button[data-row]").length')) === 1, "only the live session leads back to AGENTS");
      await press(tab, "Enter");
      check((await evaluate(tab, FOCUSED)) === contributor, "Enter selects that contributor in AGENTS");
      await press(tab, "P");
      check((await evaluate(tab, "document.activeElement?.dataset.row")) === contributor, "P goes back to the same session");
      await click(tab, '#projects [data-order="wrote"]');
      for (const [width, height] of list.sizes) {
        await resize(tab, width, height);
        const intact = await evaluate(tab, `(() => {
          const ended = document.querySelector("#projects .u-prefix");
          const visible = (el) => el.checkVisibility();
          const cells = [...document.querySelectorAll("#projects td")].filter(visible);
          return document.documentElement.scrollWidth <= document.documentElement.clientWidth
            && cells.every((cell) => cell.scrollWidth <= cell.clientWidth + 1)
            && visible(ended) !== visible(document.querySelector("#projects td.u-agents"))
            && document.querySelector("#projects [aria-sort]").textContent === "WROTE↓";
        })()`);
        check(intact, `${width}px: amounts fit and the ended session keeps its label`);
        if (dir !== undefined) {
          await evaluate(tab, `document.getElementById("projects-pane").scrollIntoView()`);
          await capture(tab, join(dir, `web-dark-${width}x${height}-project-sessions.png`));
        }
      }
      await press(tab, "Escape");
      check((await evaluate(tab, folder)) === first, "Escape returns to the same project after sorting");
      await click(tab, '#projects tr:has([data-folder$="/atlas"]) .u-worked');
      check(await evaluate(tab, sessions), "a click on the amount opens the same sessions");
      await click(tab, "#all-projects");
      check((await evaluate(tab, folder)) === first, "All projects returns to the chosen folder");
      await click(tab, '#projects [data-order="waited"]');
    } else {
      await click(tab, '#resources [data-order="mem"]');
      await press(tab, "ArrowDown");
      const host = "document.activeElement?.dataset.host";
      const first = await evaluate(tab, host);
      check(first?.startsWith("41230:"), "ArrowDown picks the host using the most memory");
      await press(tab, "Enter");
      check((await evaluate(tab, "document.activeElement.id")) === "all-resources", "the host has a way back");
      await resize(tab, 390, 240);
      await press(tab, "ArrowDown");
      await press(tab, "ArrowDown");
      const agent = await evaluate(tab, "document.activeElement?.dataset.row");
      check(!!agent && (await evaluate(tab, 'document.querySelectorAll("#resources button[data-row]").length')) === 4, "the host lists its agents, including its subagents");
      const rank = "document.activeElement.closest('tr').rowIndex";
      const beforeResume = await evaluate(tab, rank);
      const inSight = `(() => {
        const at = document.activeElement;
        const { top, bottom } = at.getBoundingClientRect();
        return at.dataset.row === "claude-ttam-ui-scout" && top > -1 && bottom < innerHeight + 1;
      })()`;
      await evaluate(tab, 'document.activeElement.scrollIntoView({ block: "end" })');
      check(await evaluate(tab, inSight), "the scout has focus at the bottom of the window");
      const resumed = (/** @type {any} */ s) => {
        s.agents.find((/** @type {any} */ a) => a.row_id === "claude-ttam-ui-general").last_activity_ms = s.captured_at_ms;
      };
      await rewritten(tab, resumed, async () => {
        check((await evaluate(tab, rank)) === beforeResume + 1 && (await evaluate(tab, inSight)), "the scout stays in view when a worker resumes ahead of it");
      });
      await press(tab, "Enter");
      check((await evaluate(tab, FOCUSED)) === agent, "Enter selects that agent");
      await press(tab, "R");
      check((await evaluate(tab, "document.activeElement?.dataset.row")) === agent, "R returns to the agent on the host");
      await press(tab, "Escape");
      check((await evaluate(tab, host)) === first, "Escape goes back to the same host");
    }
    for (const [width, height, columns, cells] of list.sizes) {
      await resize(tab, width, height);
      const shown = await evaluate(tab, `(() => {
        const [head, ...rows] = [...document.querySelectorAll("#${list.id} tr")].map((row) => [...row.children].filter((cell) => cell.checkVisibility()));
        const id = (cell) => cell.classList[1].slice(2);
        const cut = [head, ...rows].flatMap((row) => row.slice(0, -1)).filter((cell) => cell.scrollWidth > cell.clientWidth + (cell.scope === "col" ? ${CELL} : 1)).map((cell) => cell.textContent);
        return { columns: head.map(id).join(" "), rows: rows.length, same: rows.every((row) => row.length === head.length), cut, last: head.at(-1).getBoundingClientRect().width / ${CELL} };
      })()`);
      check(shown.columns === columns && shown.rows === list.rows && shown.same, `${width}px: ${title} has the columns there is room for (${shown.columns}; ${shown.rows} rows)`);
      check(shown.cut.length === 0 && shown.last >= cells + 2, `${width}px: ${title} cuts none but the last, which has ${cells} cells (${shown.cut.join(", ")}; ${shown.last.toFixed(1)} with the gap)`);
      if (dir !== undefined) {
        await evaluate(tab, `document.getElementById("${list.id}-pane").scrollIntoView()`);
        await capture(tab, join(dir, `web-dark-${width}x${height}-${list.id}.png`));
        await evaluate(tab, `window.scrollTo(0, 0)`);
      }
    }
  }
  // A font that lacks the page's signs takes them from another one, where
  // they are wider. Nothing else moves for it, and each stands in its cells.
  await evaluate(tab, `document.getElementById("help-details").open = true`);
  for (const [width, height] of [[1440, 900], [390, 844]]) {
    await resize(tab, width, height);
    const [count, moved, outside] = await evaluate(tab, `(() => {
      const [sheet] = document.styleSheets;
      const leaves = [...document.querySelectorAll("body *")].filter((e) => e.children.length === 0 && e.textContent.trim() !== "" && e.checkVisibility());
      const places = () => leaves.map((e) => { const r = e.getBoundingClientRect(); return [r.left, r.top + scrollY]; });
      const drawn = leaves.filter((e) => e.matches(".drawn"));
      const text = document.createRange();
      const outside = drawn.filter((e) => (text.selectNodeContents(e), Math.abs(text.getBoundingClientRect().left - e.getBoundingClientRect().left) > 1));
      const before = places();
      const wider = sheet.insertRule(".drawn { letter-spacing: 0.5ch }", sheet.cssRules.length);
      const after = places();
      sheet.deleteRule(wider);
      return [drawn.length, leaves.filter((e, i) => after[i].some((at, n) => Math.abs(at - before[i][n]) > 1)).map((e) => e.textContent), outside.map((e) => e.textContent)];
    })()`);
    check(count > 100 && moved.length === 0, `${width}px: wider signs in ${count} drawn runs move nothing (${moved.length} moved: ${moved.slice(0, 5).join(" | ")})`);
    check(outside.length === 0, `${width}px: each drawn run starts in its own cells (${outside.length} outside: ${outside.slice(0, 5).join(" | ")})`);
  }
  await evaluate(tab, `document.getElementById("help-details").open = false`);
  for (const key of ["P", "R"]) await press(tab, key);

  const cut = await evaluate(tab, `[...document.querySelectorAll("#helpers td")].filter((c) => c.scrollWidth > c.clientWidth + 1).length`);
  check(cut === 0, `390px: HELPERS wraps its labels and details rather than cut them (${cut} cut)`);
  if (dir !== undefined) {
    await evaluate(tab, `document.getElementById("helpers-pane").scrollIntoView()`);
    await capture(tab, join(dir, "web-dark-390x844-helpers.png"));
    await evaluate(tab, `window.scrollTo(0, 0)`);
  }
  await tab.send("Emulation.clearDeviceMetricsOverride");
}

const DIALOG_OPEN = `document.getElementById("end-dialog").open`;
const MESSAGE = `document.getElementById("end-message").textContent`;
const FOCUS = `document.activeElement?.id ?? null`;

/**
 * In a tab of its own on the run at `origin`: a refused row says why and
 * opens nothing; the dialog opens with the focus on Cancel and a stand-in for
 * its confirm button, which no pointer or key that went down before the dwell
 * and comes up after turns into a confirm; the button confirms once by a
 * click, Space or Enter, and Escape closes the dialog, at a desktop's and a
 * phone's widths; shots with `dir`.
 * @param {any} cdp @param {string} origin @param {string} link @param {string | undefined} dir
 */
async function endSession(cdp, origin, link, dir) {
  /** @type {any} */
  let tab = null;
  try {
    tab = await openTab(cdp, "end tab", origin);
    await navigate(tab, link);
    check((await waitStatus(tab, ["live"], LIVE_MS)) !== null, "end tab: the link is live");
    await resize(tab, 1440, 900);
    const choose = async (/** @type {string} */ row) => {
      if ((await evaluate(tab, `document.querySelector('[data-row-id="${row}"]')?.dataset.chosen ?? null`)) !== "") await click(tab, `[data-row-id="${row}"]`);
      await evaluate(tab, `document.getElementById("end-actions").scrollIntoView({ block: "nearest" })`);
    };
    /** Checks the chosen row. Returns "dialog" or the message it shows instead. */
    const open = async () => {
      await evaluate(tab, `document.getElementById("end-message").textContent = ""`);
      await click(tab, "#end-open");
      return waitFor(tab, `${DIALOG_OPEN} ? "dialog" : ${MESSAGE} || null`, 10_000);
    };
    const rows = await evaluate(tab, `[...document.querySelectorAll("#agents [data-row-id]")].map((row) => row.dataset.rowId)`);
    let endable = null;
    let refused = null;
    for (const row of rows) {
      if (endable !== null && refused !== null) break;
      await choose(row);
      const [label, forceHidden, unavailable] = await evaluate(tab, `[document.getElementById("end-open").textContent, document.getElementById("end-force").hidden, document.getElementById("details").textContent.includes(" · cannot end")]`);
      const what = await open();
      if (what === "dialog") {
        check(label === "End session…" && !unavailable, `DETAILS offers End for ${row}`);
        endable ??= row;
        await press(tab, "Escape");
      } else {
        check(label === "Check if TTAM can end it…" && forceHidden && unavailable, `DETAILS offers a check, never Force, for ${row}`);
        refused ??= { row, what, dialog: await evaluate(tab, DIALOG_OPEN) };
      }
    }
    check(refused !== null && refused.what.startsWith("cannot kill: ") && refused.dialog === false, `a row the terminal refuses says why and opens no dialog (${refused?.row}: ${refused?.what})`);
    check(endable !== null, `the demo has a row the dialog opens for (${endable})`);
    if (endable === null) return;
    await choose(endable);

    await open();
    const heading = await evaluate(tab, `document.getElementById("end-heading").textContent + " | " + document.getElementById("end-note").textContent + " | " + document.querySelectorAll("#end-facts dt").length + " facts"`);
    check((await evaluate(tab, FOCUS)) === "end-cancel", `the dialog opens with the focus on Cancel (${heading})`);
    const confirms = () => tab.requests.filter((/** @type {any} */ r) => r.url === "/api/end/confirm").length;
    const READY = `document.getElementById("end-confirm") !== null || null`;
    const DONE = `!${DIALOG_OPEN} && ${MESSAGE} === "demo data: nothing was killed" || null`;
    const NO_BUTTON = `document.getElementById("end-confirm") === null`;
    /** Where the element `id` is: [x, y, width, height]. @param {string} id @returns {Promise<number[]>} */
    const box = (id) => evaluate(tab, `(() => { const r = document.getElementById("${id}").getBoundingClientRect(); return [r.x, r.y, r.width, r.height]; })()`);
    /**
     * Where the stand-in is and what it says of itself, read at once, or null
     * once the button has taken its place.
     * @returns {Promise<{ box: number[], stand: string } | null>}
     */
    const standIn = () =>
      evaluate(
        tab,
        `(() => { const w = document.getElementById("end-wait"); if (w === null) return null; const r = w.getBoundingClientRect(); return { box: [r.x, r.y, r.width, r.height], stand: [w.tabIndex, w.getAttribute("role"), w.getAttribute("aria-disabled"), w.textContent].join(" ") }; })()`,
      );
    /** Whether two boxes are the same place and size. @param {number[]} a @param {number[]} b */
    const same = (a, b) => a.every((v, i) => Math.abs(v - (b[i] ?? NaN)) < 0.5);
    /** @param {number[]} b */
    const centre = (b) => ({ x: (b[0] ?? 0) + (b[2] ?? 0) / 2, y: (b[1] ?? 0) + (b[3] ?? 0) / 2 });
    // Every click the page is given from now, by its target's id or name.
    const HEAR = `(() => { window.smokeClicks = []; window.smokeDowns = []; if (!window.smokeHears) { window.smokeHears = true; const name = (e) => e.target.id || e.target.nodeName; document.addEventListener("click", (e) => window.smokeClicks.push(name(e)), { capture: true }); document.addEventListener("pointerdown", (e) => window.smokeDowns.push(name(e)), { capture: true }); } })()`;
    const heard = () => evaluate(tab, "window.smokeClicks");
    /** @param {"mousePressed" | "mouseMoved" | "mouseReleased"} type @param {{ x: number, y: number }} at */
    const mouse = (type, at) => tab.send("Input.dispatchMouseEvent", { type, ...at, button: "left", buttons: type === "mouseReleased" ? 0 : 1, clickCount: 1 });
    const ENTER = { key: "Enter", code: "Enter", windowsVirtualKeyCode: 13 };
    const SPACE = { key: " ", code: "Space", windowsVirtualKeyCode: 32 };
    /** Opens the dialog anew and hears every click from then on. */
    const reopen = async () => {
      if (await evaluate(tab, DIALOG_OPEN)) await press(tab, "Escape");
      await open();
      await evaluate(tab, HEAR);
    };

    // Until the dialog is ready, its confirm is a stand-in that takes no focus and says it is unavailable.
    /** @type {any} */
    let held = null;
    for (let tries = 0; tries < 5 && held === null; tries += 1) {
      await reopen();
      const wait = await standIn();
      if (wait === null) continue;
      const sent = confirms();
      await mouse("mousePressed", centre(wait.box));
      const early = await evaluate(tab, NO_BUTTON);
      const ready = await waitFor(tab, READY, LIVE_MS);
      const button = await box("end-confirm");
      await mouse("mouseReleased", centre(wait.box));
      await sleep(500);
      if (early && ready === true) held = { stand: wait.stand, place: same(wait.box, button), open: await evaluate(tab, DIALOG_OPEN), sent: confirms() - sent, clicks: await heard() };
    }
    check(held !== null && held.stand.startsWith("-1 button true ") && held.place, `before the dwell the confirm is a stand-in that takes no focus and is unavailable, and the button takes its place and size (${held?.stand}; same place: ${held?.place})`);
    check(held !== null && held.open && held.sent === 0 && !held.clicks.includes("end-confirm"), `a pointer pressed on the stand-in and let go on the button after the dwell confirms nothing (${JSON.stringify(held)})`);

    if (!(await evaluate(tab, DIALOG_OPEN))) await reopen();
    await waitFor(tab, READY, LIVE_MS);
    await evaluate(tab, HEAR);
    let sent = confirms();
    await mouse("mousePressed", centre(await box("end-cancel")));
    await mouse("mouseMoved", centre(await box("end-confirm")));
    await mouse("mouseReleased", centre(await box("end-confirm")));
    await sleep(500);
    const dragged = { open: await evaluate(tab, DIALOG_OPEN), sent: confirms() - sent, clicks: await heard() };
    // The drag selected text, which later shots would show.
    await evaluate(tab, "getSelection().removeAllRanges()");
    check(dragged.open && dragged.sent === 0 && !dragged.clicks.includes("end-confirm"), `a pointer pressed on Cancel and let go on the button confirms nothing (${JSON.stringify(dragged)})`);

    await evaluate(tab, HEAR);
    sent = confirms();
    await click(tab, "#end-confirm");
    const clicked = { done: await waitFor(tab, DONE, 10_000), sent: confirms() - sent, clicks: await heard() };
    check(clicked.done === true && clicked.sent === 1, `after the dwell a click on the button confirms once (${JSON.stringify(clicked)})`);

    // A tap's click goes to whatever is under the finger when it lifts, which can be the button that replaced the stand-in.
    await tab.send("Emulation.setTouchEmulationEnabled", { enabled: true, maxTouchPoints: 1 });
    /** @param {"touchStart" | "touchEnd"} type @param {{ x: number, y: number }} at */
    const touch = (type, at) => tab.send("Input.dispatchTouchEvent", { type, touchPoints: type === "touchEnd" ? [] : [{ ...at, id: 1 }] });
    /** @type {any} */
    let tapped = null;
    for (let tries = 0; tries < 5 && tapped === null; tries += 1) {
      await reopen();
      const wait = await standIn();
      if (wait === null) continue;
      const sent = confirms();
      await evaluate(tab, HEAR);
      await touch("touchStart", centre(wait.box));
      // Where the press itself went, whatever stands there by now.
      const early = (await evaluate(tab, "window.smokeDowns")).includes("end-wait");
      const ready = await waitFor(tab, READY, LIVE_MS);
      await touch("touchEnd", centre(wait.box));
      // The browser gave the click to the button: the case under test, rather than a long press that clicks nothing.
      const given = await waitFor(tab, `window.smokeClicks.includes("end-confirm") || null`, LIVE_MS);
      if (early && ready === true && given === true) tapped = { open: await evaluate(tab, DIALOG_OPEN), sent: confirms() - sent, clicks: await heard() };
    }
    check(tapped !== null && tapped.open && tapped.sent === 0, `a touch begun on the stand-in and lifted on the button after the dwell, whose click the browser gives the button, confirms nothing (${JSON.stringify(tapped)})`);
    if (!(await evaluate(tab, DIALOG_OPEN))) {
      // A tap that did confirm has its outcome to come before the dialog opens again.
      await waitFor(tab, DONE, 10_000);
      await reopen();
    }
    await waitFor(tab, READY, LIVE_MS);
    await evaluate(tab, HEAR);
    sent = confirms();
    const at =centre(await box("end-confirm"));
    await touch("touchStart", at);
    await touch("touchEnd", at);
    const tap = { done: await waitFor(tab, DONE, 10_000), sent: confirms() - sent, clicks: await heard() };
    check(tap.done === true && tap.sent === 1, `a tap on the button confirms once (${JSON.stringify(tap)})`);
    await tab.send("Emulation.setTouchEmulationEnabled", { enabled: false });

    // Enter held on the opener opens the dialog and repeats across its dwell.
    await evaluate(tab, `document.getElementById("end-message").textContent = ""; document.getElementById("end-open").focus()`);
    await evaluate(tab, HEAR);
    sent = confirms();
    await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...ENTER, text: "\r" });
    const opened = await waitFor(tab, `${DIALOG_OPEN} || null`, 10_000);
    const ready = await waitFor(tab, READY, LIVE_MS);
    for (let n = 0; n < 3; n += 1) {
      await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...ENTER, text: "\r", autoRepeat: true });
      await sleep(100);
    }
    await tab.send("Input.dispatchKeyEvent", { type: "keyUp", ...ENTER });
    await sleep(500);
    const repeated = { opened, ready, sent: confirms() - sent, clicks: await heard(), message: await evaluate(tab, MESSAGE) };
    check(opened === true && ready === true && repeated.sent === 0 && !repeated.clicks.includes("end-confirm"), `Enter held down from the opener, repeating after the dwell, confirms nothing (${JSON.stringify(repeated)})`);

    // The same, with the focus moved from Cancel to the button while Enter repeats.
    await evaluate(tab, `document.getElementById("end-message").textContent = ""; document.getElementById("end-open").focus()`);
    await evaluate(tab, HEAR);
    sent = confirms();
    await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...ENTER, text: "\r" });
    await waitFor(tab, `${DIALOG_OPEN} || null`, 10_000);
    await waitFor(tab, READY, LIVE_MS);
    const enterFrom = await evaluate(tab, FOCUS);
    await evaluate(tab, `document.getElementById("end-confirm").focus()`);
    const enterTo = await evaluate(tab, FOCUS);
    for (let n = 0; n < 3; n += 1) await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...ENTER, text: "\r", autoRepeat: true });
    await tab.send("Input.dispatchKeyEvent", { type: "keyUp", ...ENTER });
    const movedEnter = { from: enterFrom, to: enterTo, open: await evaluate(tab, DIALOG_OPEN), sent: confirms() - sent, clicks: await heard() };
    check(enterFrom === "end-cancel" && enterTo === "end-confirm" && movedEnter.open && movedEnter.sent === 0 && !movedEnter.clicks.includes("end-confirm"), `Enter held from the opener while the focus moves from Cancel to the button, repeating there, confirms nothing (${JSON.stringify(movedEnter)})`);

    /** Opens the dialog, waits for its button and moves the focus to it with Tab. */
    const toButton = async () => {
      await reopen();
      await waitFor(tab, READY, LIVE_MS);
      await press(tab, "Tab");
      return evaluate(tab, FOCUS);
    };
    let focus = await toButton();
    sent = confirms();
    await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...SPACE, text: " " });
    for (let n = 0; n < 3; n += 1) {
      await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...SPACE, text: " ", autoRepeat: true });
      await sleep(100);
    }
    const whileHeld = { open: await evaluate(tab, DIALOG_OPEN), sent: confirms() - sent };
    await tab.send("Input.dispatchKeyEvent", { type: "keyUp", ...SPACE });
    const space = { focus, whileHeld, done: await waitFor(tab, DONE, 10_000), sent: confirms() - sent, clicks: await heard() };
    check(focus === "end-confirm" && whileHeld.open && whileHeld.sent === 0 && space.done === true && space.sent === 1, `Space held on the button, repeating, confirms once when it comes up (${JSON.stringify(space)})`);

    // Space that went down on Cancel, repeating while the focus moves to the button and coming up there.
    await reopen();
    await waitFor(tab, READY, LIVE_MS);
    const spaceFrom = await evaluate(tab, FOCUS);
    sent = confirms();
    await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...SPACE, text: " " });
    await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...SPACE, text: " ", autoRepeat: true });
    await evaluate(tab, `document.getElementById("end-confirm").focus()`);
    const spaceTo = await evaluate(tab, FOCUS);
    for (let n = 0; n < 3; n += 1) await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...SPACE, text: " ", autoRepeat: true });
    await tab.send("Input.dispatchKeyEvent", { type: "keyUp", ...SPACE });
    const movedSpace = { from: spaceFrom, to: spaceTo, open: await evaluate(tab, DIALOG_OPEN), sent: confirms() - sent, clicks: await heard() };
    check(spaceFrom === "end-cancel" && spaceTo === "end-confirm" && movedSpace.open && movedSpace.sent === 0 && !movedSpace.clicks.includes("end-confirm"), `Space held from Cancel, the focus moved to the button and let go there, confirms nothing (${JSON.stringify(movedSpace)})`);

    focus = await toButton();
    sent = confirms();
    await tab.send("Input.dispatchKeyEvent", { type: "keyDown", ...SPACE, text: " " });
    await tab.send("Input.dispatchKeyEvent", { type: "keyUp", ...SPACE });
    const once = { focus, done: await waitFor(tab, DONE, 10_000), sent: confirms() - sent, clicks: await heard() };
    check(focus === "end-confirm" && once.done === true && once.sent === 1, `Space pressed once on the button confirms once (${JSON.stringify(once)})`);

    focus = await toButton();
    sent = confirms();
    await press(tab, "Enter");
    const enter = { focus, done: await waitFor(tab, DONE, 10_000), sent: confirms() - sent, clicks: await heard() };
    check(focus === "end-confirm" && enter.done === true && enter.sent === 1, `Enter on the button confirms once (${JSON.stringify(enter)})`);

    await reopen();
    await press(tab, "Escape");
    check(!(await evaluate(tab, DIALOG_OPEN)) && (await evaluate(tab, FOCUS)) === "end-open" && (await evaluate(tab, MESSAGE)) === "kill cancelled", `Escape closes it, gives the focus back to its opener and says so (${await evaluate(tab, MESSAGE)})`);

    for (const scheme of ["dark", "light"]) {
      await tab.send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: scheme }] });
      for (const [width, height] of [
        [1440, 900],
        [390, 844],
        [360, 780],
      ]) {
        await resize(tab, width, height);
        await choose(endable);
        // The dialog as it waits, shot only while its stand-in is still there.
        /** @type {number[]} */
        let wait = [];
        let waiting = false;
        for (let tries = 0; tries < 5 && !waiting; tries += 1) {
          if (await evaluate(tab, DIALOG_OPEN)) await press(tab, "Escape");
          await open();
          const stand = await standIn();
          if (stand === null) continue;
          wait = stand.box;
          if (dir !== undefined) await capture(tab, join(dir, `web-${scheme}-${width}x${height}-end-wait.png`));
          waiting = await evaluate(tab, NO_BUTTON);
        }
        const ready = await waitFor(tab, READY, LIVE_MS);
        check(waiting && ready === true && same(wait, await box("end-confirm")), `${scheme} ${width}px: the button comes in its stand-in's place and size (${wait.map(Math.round).join(" ")})`);
        const over = await evaluate(tab, `document.documentElement.scrollWidth - document.documentElement.clientWidth`);
        const heights = await evaluate(tab, `["end-cancel", "end-confirm", "end-open", "end-force"].map((id) => document.getElementById(id)).filter((e) => !e.hidden).map((e) => e.id + " " + Math.round(e.getBoundingClientRect().height))`);
        const short = heights.filter((/** @type {string} */ h) => Number(h.split(" ")[1]) < 44);
        check(ready === true && over <= 0 && (width >= 600 || short.length === 0), `${scheme} ${width}px: the dialog fits, no sideways scroll${width < 600 ? ", each button at least 44 px tall" : ""} (${heights.join(", ")}; ${over} px over)`);
        if (dir !== undefined) await capture(tab, join(dir, `web-${scheme}-${width}x${height}-end-dialog.png`));
        await click(tab, "#end-confirm");
        const outcome = await waitFor(tab, `!${DIALOG_OPEN} && ${MESSAGE} === "demo data: nothing was killed" || null`, 10_000);
        check(outcome === true, `${scheme} ${width}px: a confirm after the dwell shows the demo's outcome (${await evaluate(tab, MESSAGE)})`);
        if (dir !== undefined) await capture(tab, join(dir, `web-${scheme}-${width}x${height}-end-done.png`));
      }
    }
    await tab.send("Emulation.setEmulatedMedia", { features: [] });
    check(tab.problems.length === 0, `end tab: no console error, exception or policy violation${tab.problems.length ? `:\n       ${tab.problems.join("\n       ")}` : ""}`);
  } finally {
    if (tab !== null) await cdp.send("Target.closeTarget", { targetId: tab.targetId }).catch(() => {});
  }
}

/** No sideways scroll at a phone's width, at 100% and at 200% zoom; under reduced motion the spinners stay still. */
async function narrow(tab, dir) {
  const sideways = `document.documentElement.scrollWidth - document.documentElement.clientWidth`;
  for (const [width, height] of [
    [390, 844],
    [1024, 768],
    [1440, 900],
    [1920, 1080],
  ]) {
    await resize(tab, width, height);
    note(`${width}px: ${await evaluate(tab, LAYOUT)}`);
  }
  await resize(tab, 800, 600);
  const label = await evaluate(tab, HOST_LABEL);
  check(label.startsWith("host "), `800px: a hosted group's heading shows its host label (${label})`);
  for (const width of [800, 390]) {
    await resize(tab, width, 600);
    const usage = await evaluate(tab, USAGE);
    check(!usage.includes("cut"), `${width}px: a group line shows its usage whole or not at all (${usage.join(" | ")})`);
  }
  for (const [width, height, zoom] of [
    [1440, 900, 1],
    [390, 844, 1],
    [360, 780, 1],
    [195, 422, 2],
  ]) {
    await resize(tab, width, height, zoom);
    const over = await evaluate(tab, sideways);
    note(`${width}x${height} at ${zoom * 100}%: ${await fontsOf(tab, "#agents .cell")}; ${await evaluate(tab, ROOM)}`);
    check(over <= 0, `${width * zoom}px at ${zoom * 100}%: no sideways scroll (${over} px over); ${await evaluate(tab, HEADERS)}`);
    if (over > 0) note(await evaluate(tab, `[...document.querySelectorAll("body *")].filter((e) => e.getBoundingClientRect().right > document.documentElement.clientWidth + 1).slice(0, 8).map((e) => e.tagName + "#" + e.id + "." + e.className + " " + Math.round(e.getBoundingClientRect().right)).join(" | ")`));
    if (dir !== undefined && zoom > 1) await capture(tab, join(dir, "web-dark-390x844-zoom200.png"));
  }
  await tab.send("Emulation.clearDeviceMetricsOverride");
  const spinners = `[...document.querySelectorAll('#agents [data-state="working"] .c-state')].map((c) => c.textContent).join("|")`;
  await tab.send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] });
  await sleep(300);
  const before = await evaluate(tab, spinners);
  await sleep(1500);
  check(before !== "" && (await evaluate(tab, spinners)) === before, "under reduced motion a working row's spinner stays still");
  await tab.send("Emulation.setEmulatedMedia", { features: [] });
}

/** The host label of the demo's hosted group as it shows inside its heading's line, or why it does not. */
const HOST_LABEL = `(() => {
  const cell = [...document.querySelectorAll("#agents .group")].find((g) => g.textContent.includes("codex-work"))?.querySelector(".c-title");
  const label = cell?.querySelector(".label");
  if (label === null || label === undefined || !label.checkVisibility()) return "no label";
  const [a, b] = [cell.getBoundingClientRect(), label.getBoundingClientRect()];
  return b.top >= a.top - 1 && b.bottom <= a.bottom + 1 && b.right <= a.right + 1 ? label.innerText : "outside its line";
})()`;

/** What the page shows at the tab's width: AGENTS' headers and how wide AGENT is, the top bar's lines and items, and PLAN's blocks. */
const LAYOUT = `(() => {
  const items = [...document.querySelectorAll("#bar .item")].filter((e) => e.checkVisibility());
  const lines = new Set(items.map((e) => Math.round(e.getBoundingClientRect().top))).size;
  const agent = document.querySelector("#agents [data-row-id] .c-agent");
  return "AGENTS " + ${HEADERS} + " (AGENT " + Math.round(agent.getBoundingClientRect().width) + " px); bar on " + lines + " line(s): " + items.map((e) => e.dataset.key).join(" ") + "; PLAN " + ${PLAN_BLOCKS};
})()`;

/** The fonts the browser draws the first node `selector` names in, with how many glyphs each drew. @param {any} tab @param {string} selector */
async function fontsOf(tab, selector) {
  await tab.send("DOM.enable");
  await tab.send("CSS.enable");
  const { root } = await tab.send("DOM.getDocument", { depth: 0 });
  const { nodeId } = await tab.send("DOM.querySelector", { nodeId: root.nodeId, selector });
  const { fonts } = await tab.send("CSS.getPlatformFontsForNode", { nodeId });
  return fonts.map((/** @type {any} */ font) => `${font.familyName} (${font.glyphCount} glyphs)`).join(", ");
}

/** A cell's width in px and how many cells the bar, the table and PLAN have. */
const ROOM = `(() => { const cell = ${CELL}; const cells = (id) => { const e = document.getElementById(id); const s = getComputedStyle(e); return Math.floor((e.clientWidth - parseFloat(s.paddingLeft) - parseFloat(s.paddingRight)) / cell); }; return \`a cell is \${cell.toFixed(2)} px; bar \${cells("bar")}, table \${cells("agents")}, PLAN \${cells("plan-body")} cells\`; })()`;

/** What a program prints. @param {string} program @param {string[]} args */
const said = async (program, args) => (await promisify(execFile)(program, args, { encoding: "utf8" })).stdout.trim();

// Windows gives a process's CPU time in clock ticks of 15.6 ms, each billed to
// the thread that it finds running. The cycles are what the process used, but
// Windows does not say how many a ms has, so `PerMs` runs and counts them. An
// interruption leaves a turn too few, never too many: the most of five turns
// is the nearest.
const CYCLES = `Add-Type -Namespace Smoke -Name Cycles -MemberDefinition '
  [DllImport("kernel32.dll")] static extern bool QueryProcessCycleTime(IntPtr process, out ulong cycles);
  [DllImport("kernel32.dll")] static extern bool QueryThreadCycleTime(IntPtr thread, out ulong cycles);
  public static string Of(IntPtr process) {
    ulong used;
    return QueryProcessCycleTime(process, out used) ? used.ToString() : "";
  }
  public static ulong PerMs() {
    IntPtr thisThread = (IntPtr) (-2);
    ulong most = 0, from, to;
    for (int turn = 0; turn < 5; turn++) {
      var watch = System.Diagnostics.Stopwatch.StartNew();
      if (!QueryThreadCycleTime(thisThread, out from)) return 0;
      while (watch.ElapsedMilliseconds < 20) {}
      if (!QueryThreadCycleTime(thisThread, out to) || to < from) return 0;
      most = Math.Max(most, (ulong) ((to - from) / watch.Elapsed.TotalMilliseconds));
    }
    return most;
  }'`;

/** One of the {@link CYCLES}, NaN where it is unknown. @param {string} call */
const cycles = async (call) => Number.parseInt(await said("powershell", ["-NoProfile", "-Command", `${CYCLES}; [Smoke.Cycles]::${call}`]).catch(() => ""), 10);

/**
 * The CPU time a process has used, in cycles on Windows and in ms elsewhere,
 * or NaN where it cannot be read. It never holds up the checks that run
 * beside it.
 * @param {number} pid
 */
async function cpuUsed(pid) {
  try {
    if (WINDOWS) return await cycles(`Of((Get-Process -Id ${pid}).Handle)`);
    if (MACOS) {
      // [[dd-]hh:]mm:ss.cc
      const time = await said("ps", ["-o", "time=", "-p", String(pid)]);
      const [days, clock = ""] = time.includes("-") ? time.split("-") : ["0", time];
      const seconds = clock.split(":").reduce((total, part) => total * 60 + Number(part), 0) + Number(days) * 86_400;
      return Number.isFinite(seconds) && clock !== "" ? Math.round(seconds * 1000) : NaN;
    }
    const fields = readFileSync(`/proc/${pid}/stat`, "utf8").split(") ")[1]?.split(" ") ?? [];
    // utime and stime, in clock ticks of 10 ms.
    return (Number(fields[11]) + Number(fields[12])) * 10;
  } catch {
    return NaN;
  }
}

/**
 * A ttam web and a browser of its own, whose first tab shows its page.
 * @typedef {object} Session
 * @property {import("node:child_process").ChildProcess | null} ttam
 * @property {Awaited<ReturnType<typeof startBrowser>> | null} browser
 * @property {any} cdp
 * @property {string} origin
 * @property {string} token
 * @property {string} link
 * @property {any} one The first tab.
 */

/** Starts what `session` has, with the browser's profile in `profile`. @param {Session} session @param {string} profile */
async function begin(session, profile) {
  const started = await startTtam();
  session.ttam = started.child;
  session.origin = started.origin;
  session.token = started.token;
  session.link = `${started.origin}/#token=${started.token}&run=${started.run}`;
  check(started.banner.join(" | ") === "This page can end sessions. Keep the link private. | Ctrl-C stops it.", `the run says what its link can do (${started.banner.join(" | ")})`);
  session.browser = await startBrowser(profile);
  session.cdp = session.browser.cdp;
  const { product } = await session.cdp.send("Browser.getVersion");
  note(`browser ${product}, ${process.platform}`);
  session.one = await openTab(session.cdp, "first tab", session.origin);
  // The browser's first document has the time of the browser's own start:
  // on a Windows runner it twice took longer than a later load may
  // (Edge 158, 2026-12).
  await navigate(session.one, session.link, BROWSER_MS);
  const live = await waitStatus(session.one, ["live"], LIVE_MS);
  check(live !== null, `the link shows [data-status="live"] within ${LIVE_MS} ms${live === null ? "" : ` (${live} ms)`}`);
}

/** Ends what `session` started. @param {Session} session */
async function end({ ttam, browser }) {
  if (browser !== null) {
    await browser.cdp.send("Browser.close").catch(() => {});
    browser.cdp.close();
    if (!(await exited(browser.child, 5000))) browser.child.kill();
    await exited(browser.child, 5000);
  }
  if (ttam !== null && ttam.exitCode === null && ttam.signalCode === null) {
    ttam.kill();
    await exited(ttam, 5000);
  }
}

/** Whether a tab of `session`, open or closed, met a problem. @param {Session} session */
function checkProblems({ origin }) {
  const problems = tabs.filter((tab) => tab.origin === origin).flatMap((tab) => tab.problems);
  check(problems.length === 0, `no console error, exception or policy violation${problems.length ? `:\n       ${problems.join("\n       ")}` : ""}`);
}

/**
 * The page and its checks one after another, up to the end of ttam web; shots
 * with --shots.
 * @param {Session} session
 */
async function wholePage(session) {
  const { cdp, origin, token, link, one, ttam } = session;
  check((await evaluate(one, "location.hash")) === "", "the link's fragment left the address bar");
  note(`header: ${await evaluate(one, `[...document.querySelectorAll("header p")].map((p) => p.textContent).join(" | ")`)}`);
  const first = await waitFor(one, `document.querySelector("#agents [data-row-id]")?.dataset.rowId ?? null`, LIVE_MS);
  check(first === FIRST_ROW, `the demo's first row, ${FIRST_ROW}, leads the AGENTS pane (${first})`);
  note(`AGENTS: ${await evaluate(one, `document.querySelectorAll("#agents [data-row-id]").length`)} rows; ${await evaluate(one, HEADERS)}`);
  const copied = await evaluate(one, `(() => { const all = getSelection(); all.selectAllChildren(document.querySelector('[data-row-id="claude-ttam-ui-scout"] .c-agent')); const text = all.toString(); all.removeAllRanges(); return text; })()`);
  check(copied.trim() === "└─ scout · scan fixtures", `the name of a subagent is copied as it is seen (${copied})`);
  const renders = [];
  for (let tick = 0; tick < 5; tick += 1) {
    renders.push(await evaluate(one, `performance.getEntriesByName("render").at(-1)?.duration ?? null`));
    await sleep(1000);
  }
  note(`a render took ${renders.map((ms) => (ms === null ? "?" : ms.toFixed(2))).join(", ")} ms`);
  const assets = [...one.bytes].filter(([path]) => !path.startsWith("/api/"));
  note(`assets: ${assets.length} files, ${assets.reduce((sum, [, size]) => sum + size, 0)} bytes received with headers`);
  const answer = one.bytes.get("/api/snapshot");
  if (answer !== undefined) note(`a snapshot answer: ${answer} bytes received with headers`);

  if (shots !== undefined) await shoot(one, shots);
  await openBlock(one, shots);
  await choose(one, shots);
  await narrow(one, shots);
  await changed(one, shots);
  await endSession(cdp, origin, link, shots);
  await cdp.send("Target.activateTarget", { targetId: one.targetId });
  check((await waitStatus(one, ["live"], LIVE_MS)) !== null, "back on the first tab, it is live");

  await load(one, "Page.reload");
  const reloaded = await waitStatus(one, ["live"], LIVE_MS);
  check(reloaded !== null, "a reload stays live");

  const asked = one.requests.length;
  await navigate(one, link);
  const cleaned = await waitFor(one, `location.hash === "" ? true : null`, LIVE_MS);
  check(cleaned === true, "the link pasted into the open tab loses its fragment");
  check((await waitStatus(one, ["live"], LIVE_MS)) !== null && one.requests.slice(asked).some((r) => r.url === "/api/setup"), "and the page starts again from setup, live");

  // Another run's link: what the run before showed goes at once, also under a
  // press that never ends, and an answer whose mark is not the new link's ends
  // that link.
  await resize(one, 1440, 900);
  await click(one, `[data-row-id="${FIRST_ROW}"]`);
  check((await evaluate(one, DETAILS)) !== null, "a row of the run is chosen");
  await evaluate(one, `window.presses = setInterval(() => dispatchEvent(new PointerEvent("pointerdown")), 500), dispatchEvent(new PointerEvent("pointerdown"))`);
  await navigate(one, `${origin}/#token=${token}&run=${"5".repeat(64)}`);
  const other = await waitStatus(one, ["no_token"], LIVE_MS);
  const rowsLeft = await evaluate(one, `[...document.querySelectorAll("#agents [data-row-id]")].filter((row) => row.checkVisibility()).length`);
  const chosenLeft = await evaluate(one, DETAILS);
  check(other !== null && rowsLeft === 0 && chosenLeft === null, `another run's link shows none of the run before (${rowsLeft} rows, DETAILS ${chosenLeft})`);
  await evaluate(one, `clearInterval(window.presses), dispatchEvent(new PointerEvent("pointerup"))`);
  // Past the page's pace of asking again.
  const sent = one.requests.length;
  await sleep(3000);
  check(one.requests.length === sent, `and it sends the token no more (${one.requests.length - sent} requests in 3 s)`);
  if (shots !== undefined) await capture(one, join(shots, "web-dark-1440x900-other-run.png"));
  await navigate(one, link);
  check((await waitStatus(one, ["live"], LIVE_MS)) !== null, "the printed link is live again");

  ended.add(origin);
  ttam?.kill();
  if (ttam !== null) await exited(ttam, 5000);
  const gone = await waitStatus(one, ["disconnected", "stopped"], ENDED_MS);
  check(gone !== null, `ending ttam web shows disconnected or stopped within ${ENDED_MS} ms${gone === null ? "" : ` (${gone} ms)`}`);
  check((await evaluate(one, `document.querySelectorAll("#agents [data-row-id]").length`)) > 0, "and the last rows stay");
  if (shots !== undefined) {
    await resize(one, 1440, 900);
    await evaluate(one, `window.scrollTo(0, 0)`);
    await capture(one, join(shots, `web-dark-1440x900-${await statusOf(one)}.png`));
  }
  checkProblems(session);

  // The policy is in force, and this script sees what it refuses.
  const before = one.problems.length;
  const refused = await evaluate(
    one,
    `(() => { try { document.createElement("p").innerHTML = "<b>x</b>"; return "allowed"; } catch (error) { return error.name; } })()`,
  );
  await sleep(300);
  check(refused === "TypeError" && one.problems.length > before, `Trusted Types refuse an HTML string and the refusal is seen (${refused})`);
}

/** A part that runs `checks` in the first tab. @param {(tab: any, dir?: string) => Promise<void>} checks */
const firstTab = (checks) => async (/** @type {Session} */ session) => {
  await checks(session.one, shots);
  checkProblems(session);
};

/**
 * A tab hidden behind another that shows the page, and then three windows.
 * @param {Session} session
 */
async function hiddenTab(session) {
  const { cdp, origin, link, one } = session;
  const two = await openTab(cdp, "second tab", origin);
  await navigate(two, `${origin}/`);
  check((await waitStatus(two, ["no_token"], LIVE_MS)) !== null, "a fresh tab with the cleaned address shows the token state");
  check(two.requests.every((r) => !r.url.startsWith("/api/")), "and asks the server nothing");

  check(await hiddenBehind(session, two.targetId), "the first tab is hidden behind the second");
  await navigate(two, link);
  check((await waitStatus(two, ["live"], LIVE_MS)) !== null, "the second tab with the link is live");
  const quietFrom = one.requests.length;
  const countFrom = two.requests.filter((r) => r.url === "/api/snapshot").length;
  const connectionsFrom = two.snapshotConnections.length;
  const generationsFrom = two.generations.length;
  await sleep(hiddenMs);
  const hiddenAsks = one.requests.slice(quietFrom).length;
  check(hiddenAsks === 0, `the hidden tab asks nothing for ${hiddenMs / 1000} s (${hiddenAsks} requests)`);
  const asks = two.requests.filter((r) => r.url === "/api/snapshot").length - countFrom;
  const seen = two.generations.slice(generationsFrom);
  const passes = seen.length === 0 ? 0 : Math.max(...seen) - Math.min(...seen) + 1;
  const perMinute = (n) => Math.round((n * 60_000) / hiddenMs);
  check(Math.abs(asks - passes) <= 1, `one visible tab: ${perMinute(asks)} requests and ${perMinute(passes)} passes per minute`);
  const answered = two.snapshotConnections.slice(connectionsFrom);
  const connections = new Set(answered).size;
  check(answered.length >= 2 && connections < answered.length, `and its ${answered.length} answers share ${connections} connection(s)`);

  check(await shownAgain(session), "shown again, the first tab is live with a new pass");

  // Three windows, each visible, two of them reloaded: all live, and
  // the server's passes are those of one page.
  const windows = [];
  for (let n = 0; n < 3; n += 1) {
    const tab = await openTab(cdp, `window ${n + 1}`, origin, true);
    await navigate(tab, link);
    windows.push(tab);
  }
  for (const tab of windows.slice(1)) await load(tab, "Page.reload");
  const allLive = await Promise.all(windows.map((tab) => waitStatus(tab, ["live"], LIVE_MS)));
  const from = Math.max(...windows.map((tab) => tab.generations.at(-1) ?? 0));
  await sleep(10_000);
  const to = Math.max(...windows.map((tab) => tab.generations.at(-1) ?? 0));
  const statuses = await Promise.all(windows.map((tab) => statusOf(tab)));
  check(allLive.every((ms) => ms !== null) && statuses.every((s) => s === "live") && to - from >= 8 && to - from <= 12, `three windows, two reloaded: all live (${statuses.join(" ")}), ${to - from} passes in 10 s as for one`);
  checkProblems(session);
}

/**
 * The only page hidden: ttam web runs no pass and costs next to nothing, and
 * goes on with new passes once the page is shown again.
 * @param {Session} session
 */
async function onlyPage(session) {
  const { cdp, one } = session;
  const pid = /** @type {number} */ (session.ttam?.pid);
  const blank = await cdp.send("Target.createTarget", { url: "about:blank" });
  // Hidden and shown once before, so that the quiet below is not only that of
  // a page hidden for the first time.
  const once = (await hiddenBehind(session, blank.targetId)) && (await shownAgain(session));
  check(once, "the only page, hidden and shown again, is live with a new pass");
  check(await hiddenBehind(session, blank.targetId), "and it is hidden again");
  const asksFrom = one.requests.length;
  const quietFrom = performance.now();
  // The page's open connections close at the server's 5 s idle limit,
  // which costs a little CPU once; the quiet is measured after that.
  await sleep(6_000);
  const perMs = WINDOWS ? await cycles("PerMs()") : 1;
  if (WINDOWS) note(`a thread has ${perMs.toLocaleString("en")} cycles in a ms here`);
  const idleFrom = await cpuUsed(pid);
  await sleep(idleMs);
  const used = (await cpuUsed(pid)) - idleFrom;
  // Neither holds where a reading is missing.
  check(used >= 0 && used < 10 * perMs, `the only page hidden ${idleMs / 1000} s: ttam web used ${(used / perMs).toFixed(1)} ms of CPU`);
  const asked = one.requests.slice(asksFrom).map((r) => ` ${r.url} after ${((r.at - quietFrom) / 1000).toFixed(1)} s`);
  check(asked.length === 0, `and the page asked nothing${asked.length === 0 ? "" : `: it asked${asked.join()}`}`);
  check(await shownAgain(session), "shown again after that, it is live with a new pass");
  checkProblems(session);
}

/**
 * Puts the tab `targetId` in front of the first page, and whether that page
 * then says that it is hidden. What it asks before, it asks while it shows.
 * @param {Session} session @param {string} targetId
 */
async function hiddenBehind({ cdp, one }, targetId) {
  await cdp.send("Target.activateTarget", { targetId });
  return (await waitFor(one, `document.visibilityState === "hidden" || null`, LIVE_MS)) === true;
}

/**
 * Shows the first page again, and whether it is live with a pass newer than
 * its last within LIVE_MS. A status alone can be the one it had.
 * @param {Session} session
 */
async function shownAgain({ cdp, one }) {
  const last = one.generations.at(-1) ?? 0;
  await cdp.send("Target.activateTarget", { targetId: one.targetId });
  const began = performance.now();
  while (performance.now() - began <= LIVE_MS) {
    if ((one.generations.at(-1) ?? 0) > last && (await statusOf(one).catch(() => null)) === "live") return true;
    await sleep(50);
  }
  return false;
}

async function main() {
  if (shots !== undefined) mkdirSync(shots, { recursive: true });
  const scratch = mkdtempSync(join(tmpdir(), "ttam-web-smoke-"));
  /** @type {Session[]} */
  const sessions = [];
  /** @type {[string, (session: Session) => Promise<void>][]} */
  const parts = [
    ["page", wholePage],
    ["filter", firstTab(filterByKey)],
    ["lines", firstTab(linesByKey)],
    ["events", firstTab(eventLines)],
    ["hidden tab", hiddenTab],
    ["only page", onlyPage],
  ];
  try {
    // One start after another: a browser that starts takes the machine.
    for (const [part] of parts) {
      const session = { ttam: null, browser: null, cdp: null, origin: "", token: "", link: "", one: null };
      sessions.push(session);
      const profile = join(scratch, part.replace(" ", "-"));
      // Reported before the clean-up, whose waits would blur its time.
      const begun = await running.run(part, () => begin(session, profile).then(() => true, report));
      if (!begun) return;
    }
    await Promise.all(parts.map(([part, checks], index) => running.run(part, () => checks(/** @type {Session} */ (sessions[index])).catch(report))));
  } finally {
    await Promise.all(sessions.map(end));
    // The browser's helper processes can hold the profile for a moment, on
    // Windows longer than the retries: a folder left in the temporary
    // directory is no failure, and must not hide the one before it.
    try {
      rmSync(scratch, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 });
    } catch (error) {
      note(`the temporary folder ${scratch} stays: ${/** @type {any} */ (error).code ?? error}`);
    }
  }
}

/** An error that ended the run, with the context of the first failure. @param {any} error */
function report(error) {
  say("FAIL", String(error?.stack ?? error));
  failFirst();
}

main().then(
  () => process.exit(failed ? 1 : 0),
  (error) => {
    report(error);
    process.exit(1);
  },
);
