// The page's pace and connection state. One request or one ask timer at a
// time, and neither while the tab is hidden: the server runs a pass only when a
// page asks, so a hidden tab must cost nothing. Every callback carries the
// epoch it started in; hiding and a new link start a new epoch, so an answer or
// timer from before neither renders nor arms. Only an answer that carries the
// mark of the link's run says anything of the run (token.js).
import { readRefusal, readSetup, readSnapshotAnswer, readWaiting } from "./reader.js";

/** @typedef {import("./wire.js").Setup} Setup */
/** @typedef {import("./wire.js").SnapshotLine} SnapshotLine */
/** @typedef {import("./wire.js").Waiting} Waiting */
/** @typedef {import("./token.js").Access} Access */

export const RETRY_MS = 2000;
export const JITTER_MS = 250;
export const TICK_MS = 1000;
/** ttam web sends Retry-After 1 or 2; a value past these bounds is no reason to spin or to stop. */
const SHORTEST_RETRY_MS = 1000;
const LONGEST_RETRY_MS = 10_000;
/** ttam web writes an answer within this, past a snapshot's wait for its pass. */
const ANSWER_MS = 10_000;
/** A snapshot answer is tens of KiB; this bounds what another program on the port can make the tab hold. */
const MAX_ANSWER_BYTES = 8 * 1024 * 1024;

/**
 * What the page shows, in precedence order: the first that holds wins.
 * "unreadable" is an answer of the link's run that is none it sends;
 * "disconnected" is no answer, or one the page cannot tell is the run's.
 * @typedef {"no_token" | "stopped" | "unreadable" | "disconnected" | "connecting" | "stale" | "settling" | "live"} Shown
 */

/**
 * A snapshot as it arrived: with the setup of its run, and both clocks at
 * arrival, so that its age keeps growing when the wall clock steps back.
 * @typedef {object} Held
 * @property {SnapshotLine} line
 * @property {Setup} setup
 * @property {number} wall_ms The later of the wall clock at arrival and the capture.
 * @property {number} mono_ms The monotonic clock at arrival.
 */

/**
 * What the last answer said. "answered" holds a snapshot; every other state
 * keeps the last one the page had, for its rows to stay, dated.
 * @typedef {"no_token" | "stopped" | "unreadable" | "disconnected" | "connecting"} Problem
 * @typedef {{ link: Problem, held: Held | null } | { link: "answered", held: Held }} Link
 */

/**
 * @typedef {object} View
 * @property {Shown} state
 * @property {SnapshotLine | null} line The newest snapshot line, kept in every state.
 * @property {Setup | null} setup The setup of the run `line` came from; with no line, the current run's.
 * @property {number} now_ms What every age is measured to: the wall clock, but never less than
 *   the held snapshot's arrival plus the monotonic time since.
 * @property {boolean} actions Whether the page can end a session now: the tab has a link, and that
 *   link's own setup has come.
 * @property {Waiting | null} waiting What the run's pass waits for, as its last answer said.
 */

/**
 * The fetch options of every request: no cookie, no cache, no referrer, and
 * no redirect followed. ttam web sends none, so one is an answer the page
 * cannot read rather than a server it cannot reach. Only an action posts,
 * with a JSON body.
 * @typedef {object} Ask
 * @property {"GET" | "POST"} method
 * @property {{ Authorization: string, "Content-Type"?: "application/json" }} headers
 * @property {string} [body]
 * @property {"omit"} credentials
 * @property {"no-store"} cache
 * @property {"no-referrer"} referrerPolicy
 * @property {"manual"} redirect
 * @property {AbortSignal} signal
 */

/**
 * @typedef {object} Answer
 * @property {number} status 0 for a redirect the browser holds back.
 * @property {{ get(name: string): string | null }} headers
 * @property {ReadableStream<Uint8Array> | null} body
 */

/**
 * @typedef {object} Deps
 * @property {(path: string, ask: Ask) => Promise<Answer>} fetch
 * @property {(run: () => void, ms: number) => number} setTimer
 * @property {(id: number) => void} clearTimer
 * @property {() => number} now Wall clock, Unix epoch milliseconds, as captured_at_ms.
 * @property {() => number} monotonic Milliseconds that never step back; may stand still while the machine sleeps.
 * @property {() => number} random In [0, 1).
 * @property {() => boolean} visible
 * @property {(view: View) => void} report
 * @property {(error: unknown) => void} fault Gets what `report` throws, which must not stop the pace.
 * @property {() => void} forget The link is no good: the server refused its token, or another program answered.
 * @property {(mark: string) => Promise<string>} digest A mark's fingerprint, as token.js makes it.
 */

/**
 * What one answer means for the page.
 * @typedef {{ kind: "setup", setup: Setup }
 *   | { kind: "snapshot", line: SnapshotLine, setup: Setup, next_ms: number, waiting: Waiting | null }
 *   | { kind: "problem", link: Problem, retry_ms: number | null, waiting?: Waiting | null }} Outcome
 */

/** @type {Outcome} */
const UNREADABLE = { kind: "problem", link: "unreadable", retry_ms: RETRY_MS };
/** @type {Outcome} */
const UNREACHED = { kind: "problem", link: "disconnected", retry_ms: RETRY_MS };
/** @type {Outcome} */
const NO_LINK = { kind: "problem", link: "no_token", retry_ms: null };

/**
 * Whose an answer is by the mark it carries: the link's run's, another
 * program's, or one the page cannot tell, which carries none.
 * @typedef {"run" | "other" | "unknown"} Whose
 */

/**
 * @param {Whose} whose
 * @param {Setup | null} setup The run's setup the request was sent under; with none it asked for setup.
 * @param {number} status
 * @param {{ get(name: string): string | null }} headers
 * @param {string | null} body Null when it was too long to read, or not read.
 * @returns {Outcome}
 */
export function judge(whose, setup, status, headers, body) {
  // Taken without a mark, since the run cannot vouch for a token it does not
  // know. It only stops the tab and drops its link, which is right whether
  // the run or another program on the port says so.
  if (status === 401) return NO_LINK;
  // A program that answers with a mark it cannot make has the link but is
  // not the run: the token is sent to it no more.
  if (whose === "other") return NO_LINK;
  if (whose === "unknown") return UNREACHED;
  if (body === null) return UNREADABLE;
  if (status === 200 && setup === null) {
    const read = readSetup(body);
    return read.ok ? { kind: "setup", setup: read.value } : UNREADABLE;
  }
  // Only an answer to a snapshot request says what the pass waits for.
  const header = setup === null ? null : headers.get("Ttam-Waiting");
  const told = header === null ? null : readWaiting(header);
  if (told !== null && !told.ok) return UNREADABLE;
  const waiting = told === null ? null : told.value;
  if (status === 200 && setup !== null) {
    const line = readSnapshotAnswer(body);
    const next = digits(headers.get("Ttam-Next-Ms"));
    // ttam web never sends more than one interval, except while its pass
    // stands still, when it asks for no more than a retry's pace.
    const most = waiting === null ? setup.interval_ms : Math.max(setup.interval_ms, LONGEST_RETRY_MS);
    return line.ok && next !== null
      ? { kind: "snapshot", line: line.value, setup, next_ms: Math.min(next, most), waiting }
      : UNREADABLE;
  }
  if (status === 401) return { kind: "problem", link: "no_token", retry_ms: null };
  if (status !== 503) return UNREADABLE;
  const reason = readRefusal(body);
  const seconds = digits(headers.get("Retry-After"));
  const after = seconds === null ? RETRY_MS : Math.min(Math.max(seconds * 1000, SHORTEST_RETRY_MS), LONGEST_RETRY_MS);
  switch (reason.ok ? reason.value : null) {
    case "shutting_down":
      return { kind: "problem", link: "stopped", retry_ms: null };
    case "starting":
      return { kind: "problem", link: "connecting", retry_ms: after, waiting };
    default:
      return UNREADABLE;
  }
}

/** A header of decimal digits; ttam web never sends Retry-After as a date. @param {string | null} text */
function digits(text) {
  return text !== null && /^[0-9]+$/.test(text) ? Number(text) : null;
}

/**
 * The body as text, or null once it is longer than MAX_ANSWER_BYTES.
 * @param {ReadableStream<Uint8Array> | null} body
 * @returns {Promise<string | null>}
 */
async function bodyText(body) {
  if (body === null) return "";
  const reader = body.getReader();
  const decoder = new TextDecoder();
  let text = "";
  let size = 0;
  for (;;) {
    const chunk = await reader.read();
    if (chunk.done) return text + decoder.decode();
    size += chunk.value.byteLength;
    if (size > MAX_ANSWER_BYTES) {
      reader.cancel().catch(() => {});
      return null;
    }
    text += decoder.decode(chunk.value, { stream: true });
  }
}

/**
 * @param {Link} link
 * @param {number} now_ms As View's.
 * @returns {Shown}
 */
export function shown(link, now_ms) {
  if (link.link !== "answered") return link.link;
  const { line, setup } = link.held;
  if (now_ms - line.snapshot.captured_at_ms > setup.stale_after_ms) return "stale";
  return line.settling ? "settling" : "live";
}

/**
 * @param {Deps} deps
 */
export function createClient(deps) {
  let epoch = 0;
  let visible = deps.visible();
  /** @type {Access | null} */
  let access = null;
  /** @type {Link} */
  let link = { link: "connecting", held: null };
  /** What the run's pass waits for, as the last answer said. @type {Waiting | null} */
  let waiting = null;
  /** This link's setup; until it comes, the page asks for it. @type {Setup | null} */
  let setup = null;
  /** The mark this link's run has shown, which needs no hash again. @type {string | null} */
  let trusted = null;
  /** @type {{ kind: "idle" } | { kind: "asking", abort: AbortController, deadline: number } | { kind: "waiting", timer: number }} */
  let slot = { kind: "idle" };
  /** @type {number | null} */
  let tick = null;

  function report() {
    const { held } = link;
    const wall = deps.now();
    const now_ms = held === null ? wall : Math.max(wall, held.wall_ms + deps.monotonic() - held.mono_ms);
    try {
      deps.report({ state: shown(link, now_ms), line: held?.line ?? null, setup: held?.setup ?? setup, now_ms, actions: acting(), waiting });
    } catch (error) {
      deps.fault(error);
    }
  }

  /** Whether an action may go: under a link whose own setup has come. */
  const acting = () => access !== null && setup !== null;

  /**
   * The link is no good: the server refused its token, or another program
   * answered for the run. Nothing of it stays usable, for a poll or an
   * action, and an answer under way to either says nothing.
   */
  function endLink() {
    epoch += 1;
    cancel();
    access = null;
    setup = null;
    trusted = null;
    waiting = null;
    link = { link: "no_token", held: link.held };
    deps.forget();
    report();
  }

  function cancel() {
    if (slot.kind === "asking") {
      slot.abort.abort();
      deps.clearTimer(slot.deadline);
    }
    if (slot.kind === "waiting") deps.clearTimer(slot.timer);
    slot = { kind: "idle" };
  }

  function stopTick() {
    if (tick !== null) deps.clearTimer(tick);
    tick = null;
  }

  function startTick() {
    stopTick();
    tick = deps.setTimer(function beat() {
      tick = deps.setTimer(beat, TICK_MS);
      report();
    }, TICK_MS);
  }

  /**
   * @param {Access} given The link the request was sent with.
   * @param {string | null} mark
   * @returns {Promise<Whose>}
   */
  async function whose(given, mark) {
    if (mark === null) return "unknown";
    if (mark === trusted) return "run";
    if ((await deps.digest(mark)) !== given.fingerprint) return "other";
    if (given === access) trusted = mark;
    return "run";
  }

  /** @param {number} ms */
  function arm(ms) {
    const mine = epoch;
    slot = {
      kind: "waiting",
      timer: deps.setTimer(() => {
        if (mine !== epoch) return;
        slot = { kind: "idle" };
        void ask();
      }, ms),
    };
  }

  async function ask() {
    const given = access;
    if (!visible || given === null || link.link === "no_token" || link.link === "stopped") return;
    cancel();
    const mine = epoch;
    const under = setup;
    const abort = new AbortController();
    // Ends a request that no answer ends, as when a hung program holds the port.
    const deadline = deps.setTimer(() => abort.abort(), (under?.stale_after_ms ?? 0) + ANSWER_MS);
    slot = { kind: "asking", abort, deadline };
    /** @type {Outcome} */
    let outcome;
    try {
      const answer = await deps.fetch(under === null ? "/api/setup" : "/api/snapshot", {
        method: "GET",
        headers: { Authorization: `Bearer ${given.token}` },
        credentials: "omit",
        cache: "no-store",
        referrerPolicy: "no-referrer",
        redirect: "manual",
        signal: abort.signal,
      });
      // The head alone says whether the link holds: a refused token whatever
      // mark stands beside it, and otherwise the mark. A body that another
      // program never ends must not turn that into a request to try again.
      const refused = answer.status === 401;
      const from = refused ? "unknown" : await whose(given, answer.headers.get("Ttam-Run"));
      const read = !refused && from === "run";
      if (!read) answer.body?.cancel().catch(() => {});
      outcome = judge(from, under, answer.status, answer.headers, read ? await bodyText(answer.body) : null);
    } catch {
      outcome = UNREACHED;
    }
    if (mine === epoch) {
      deps.clearTimer(deadline);
      slot = { kind: "idle" };
    } else if (!(outcome === NO_LINK && same(given))) {
      // A link that is no good stays so when the tab hid or the same link
      // came again while the answer was judged: its token goes out no more.
      return;
    }
    apply(outcome);
  }

  /** Whether the tab has `given` still, or the same link again. @param {Access} given */
  const same = (given) => access?.token === given.token && access.fingerprint === given.fingerprint;

  /** @param {Outcome} outcome */
  function apply(outcome) {
    // An answer that does not say what the pass waits for leaves it unknown.
    waiting = outcome.kind === "setup" ? waiting : (outcome.waiting ?? null);
    switch (outcome.kind) {
      case "setup":
        setup = outcome.setup;
        void ask();
        report();
        return;
      case "snapshot": {
        const { line } = outcome;
        const wall_ms = Math.max(deps.now(), line.snapshot.captured_at_ms);
        link = { link: "answered", held: { line, setup: outcome.setup, wall_ms, mono_ms: deps.monotonic() } };
        arm(outcome.next_ms);
        report();
        return;
      }
      case "problem":
        if (outcome.link === "no_token") return endLink();
        link = { link: outcome.link, held: link.held };
        if (outcome.retry_ms !== null) arm(outcome.retry_ms + Math.floor(deps.random() * (JITTER_MS + 1)));
        report();
        return;
    }
  }

  return {
    /** The link the tab has now. */
    link: () => access,

    /**
     * The page's POST of `body` to `path`, sent once and only while the tab
     * still has the link `under` and that link's setup has come. Whose
     * the answer is by its mark, whether the tab still had that link when it
     * came, and its body only when it is the run's. An answer that ends the
     * link, a refused token or another program's mark, ends it as a poll's
     * does, also when the same link came again since.
     * @param {string} path @param {unknown} body @param {Access} under
     * @returns {Promise<import("./end.js").Sent>}
     */
    async act(path, body, under) {
      if (under !== access || !acting()) return { whose: "unknown", current: false, status: 0, body: null };
      const abort = new AbortController();
      // The server waits for a pass and then up to its kill wait.
      const deadline = deps.setTimer(() => abort.abort(), (setup?.stale_after_ms ?? 0) + ANSWER_MS);
      try {
        const answer = await deps.fetch(path, {
          method: "POST",
          headers: { Authorization: `Bearer ${under.token}`, "Content-Type": "application/json" },
          body: JSON.stringify(body),
          credentials: "omit",
          cache: "no-store",
          referrerPolicy: "no-referrer",
          redirect: "manual",
          signal: abort.signal,
        });
        // As a poll reads it: a refused token whatever mark stands beside it.
        const refused = answer.status === 401;
        const from = refused ? "unknown" : await whose(under, answer.headers.get("Ttam-Run"));
        if (from !== "run") answer.body?.cancel().catch(() => {});
        // By value, as a poll's: the same link pasted again is a new object.
        if ((refused || from === "other") && same(under)) endLink();
        const text = from === "run" ? await bodyText(answer.body) : null;
        return { whose: from, current: under === access, status: answer.status, body: text };
      } catch {
        return { whose: "unknown", current: under === access, status: 0, body: null };
      } finally {
        deps.clearTimer(deadline);
      }
    },

    /**
     * The link from the page load or a new link: a new epoch, from setup.
     * @param {Access | null} next
     */
    start(next) {
      epoch += 1;
      cancel();
      // Rows of another run, or of no known run, must not show under this link.
      const sameRun = next !== null && access !== null && next.fingerprint === access.fingerprint;
      access = next;
      setup = null;
      trusted = null;
      // What a pass of another run, or of no known run, waits for is not this link's.
      if (!sameRun) waiting = null;
      link = { link: next === null ? "no_token" : "connecting", held: sameRun ? link.held : null };
      if (visible && tick === null) startTick();
      void ask();
      report();
    },

    show() {
      if (visible) return;
      visible = true;
      startTick();
      void ask();
      report();
    },

    hide() {
      if (!visible) return;
      visible = false;
      epoch += 1;
      cancel();
      stopTick();
    },
  };
}
