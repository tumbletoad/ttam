// The terminal view's text rules (crates/ttam/src/ui/text.rs), so that a cell of the page says
// what the same cell of the terminal says. crates/ttam/tests/fixtures/web/cells.json holds
// the terminal's own output for the page's tests to compare against.
import { CLASSES, STARTS } from "./widths.js";

/**
 * A run of text in one role: `[text]` takes no colour, `[text, role, ...flags]`
 * the colour of a role of /theme.css. A provider's role is `provider-<id>`.
 * `soft` marks a reported row's state, which the terminal draws in a paler hue.
 * The others are for a screen reader: it skips a `drawn` run, which says
 * nothing beside the words around it, such as a line, a meter or a state's
 * mark, and says what follows `as:` for a sign that stands for words. Where
 * only a part of the run is such a sign, that part follows `sign:`.
 * @typedef {"bold" | "italic" | "soft" | "drawn" | `as:${string}` | `sign:${string}`} Flag
 * @typedef {readonly [string] | readonly [string, string, ...Flag[]]} Seg
 */

/** @param {string} text @param {string} role @param {...Flag} flags @returns {Seg} */
export const seg = (text, role, ...flags) => [text, role, ...flags];
/** @param {string} text @returns {Seg} */
export const blank = (text) => [text];
/** Whether a flag is only for a screen reader. @param {string} flag */
export const unseen = (flag) => /^(drawn$|as:|sign:)/u.test(flag);

// Rust's char::is_whitespace, which str::trim uses: JavaScript's trim also
// takes U+FEFF and leaves U+0085.
const SPACE = "\\t\\n\\v\\f\\r \\u0085\\u00a0\\u1680\\u2000-\\u200a\\u2028\\u2029\\u202f\\u205f\\u3000";
const LEADING = new RegExp(`^[${SPACE}]+`, "u");
const TRAILING = new RegExp(`[${SPACE}]+$`, "u");
/** @param {string} text */
export const trimEnd = (text) => text.replace(TRAILING, "");
/** @param {string} text */
export const trim = (text) => trimEnd(text.replace(LEADING, ""));

/** Control characters and line separators become spaces, and what only directs the text around it goes. @param {string} text */
export const clean = (text) => text.replace(/\p{Bidi_Control}/gu, "").replace(/[\u0000-\u001f\u007f-\u009f\u2028\u2029]/gu, " ");

/** What a line shows of a text, without the space around that. @param {string} text */
export const lineOf = (text) => trim(clean(text));

/** The line of a text, null where that is empty. Whether there is a text and whether two say the same is decided on this. @param {string | null} text */
export const said = (text) => (text === null ? "" : lineOf(text)) || null;

const segmenter = new Intl.Segmenter(undefined, { granularity: "grapheme" });
/**
 * Printable code points that each make a grapheme cluster of their own, and
 * so a cluster as wide as the code point alone: Latin, spacing modifiers,
 * punctuation, arrows, technical signs, box drawing, blocks, shapes, braille
 * and dingbats. The table's lines, meters and marks are all in it, and text
 * made of them needs no segmenter.
 */
export const ONE_CLUSTER_EACH = /^[\x20-\x7e -˿‐-‧‰-⁞←-⏿─-◿✀-➿⠀-⣿]*$/u;
/** @param {string} text */
const graphemes = (text) => (ONE_CLUSTER_EACH.test(text) ? Array.from(text) : Array.from(segmenter.segment(text), (part) => part.segment));

// The terminal measures each grapheme cluster with unicode-width's string
// width, and ratatui adds a cell for each halfwidth sound mark (U+FF9E,
// U+FF9F). widths.js holds what that rule says of every code point;
// clusterWidth runs the crate's sequence states over them. Its
// script-specific ligature states (Arabic, Hebrew, Khmer and a few more) only
// join characters of two clusters, which the terminal never measures together.
const RUN_AT = new Uint32Array(STARTS.length);
STARTS.reduce((at, step, index) => (RUN_AT[index] = at + step), 0);
/** @param {number} cp */
function classOf(cp) {
  let [low, high] = [0, RUN_AT.length - 1];
  while (low < high) {
    const mid = (low + high + 1) >> 1;
    if (/** @type {number} */ (RUN_AT[mid]) <= cp) low = mid;
    else high = mid - 1;
  }
  return /** @type {number} */ (CLASSES[low]);
}
// A class's bits: the width alone, then how the code point joins a cluster.
const ALONE = 0b11;
const EMOJI = 0b100;
const STARTS_PRESENTATION = 0b1000;
const MODIFIER_BASE = 0b1_0000;
const TEXT_PRESENTATION = 0b10_0000;

// unicode-width's states, with its bits.
const DEFAULT = 0;
const LINE_FEED = 0b1;
const MODIFIER = 0b10;
const INDICATOR = 0b11;
const INDICATORS = 0b100;
const PRESENTATION = 0b101;
const ZWJ = 0b0001_0000_0000_0110;
const KEYCAP_ZWJ = 0b0001_0000_0000_0111;
const INDICATOR_ZWJ = 0b1001;
const EVEN_INDICATOR_ZWJ = 0b1010;
const ODD_INDICATOR_ZWJ = 0b1011;
const TAG_END = 0b1_0000;
const TAG_DIGITS = [0b1_0001, 0b1_0010, 0b1_0011];
const TAG_LETTERS = [0b1_1001, 0b1_1010, 0b1_1011, 0b1_1100, 0b1_1101, 0b1_1110];
const VS1_2_3 = 0b0000_0010_0000_0000;
const VS15 = 0b0100_0000_0000_0000;
const VS16 = 0b1000_0000_0000_0000;
const JOINS_EMOJI = new Set([PRESENTATION, INDICATORS, EVEN_INDICATOR_ZWJ, ODD_INDICATOR_ZWJ, MODIFIER]);
const QUOTES = new Set([0x2018, 0x2019, 0x201c, 0x201d]);
/** @param {number} cp */
const isIndicator = (cp) => cp >= 0x1f1e6 && cp <= 0x1f1ff;
/** @param {number} cp */
const isModifier = (cp) => cp >= 0x1f3fb && cp <= 0x1f3ff;

/** A code point's own cells and state. @param {number} cp @param {number} cls @returns {[number, number]} */
function lookup(cp, cls) {
  if (cp === 0xfe01) return [0, VS1_2_3];
  if (cp === 0xfe0e) return [0, VS15];
  if (cp === 0xfe0f) return [0, VS16];
  if (isIndicator(cp)) return [1, INDICATOR];
  if (isModifier(cp)) return [2, MODIFIER];
  return [cls & ALONE, cls & EMOJI ? PRESENTATION : DEFAULT];
}

/** One step right to left: the cells of `cp` given the state of what follows it, and its own state. @param {number} cp @param {number} next @returns {[number, number]} */
function step(cp, next) {
  const cls = classOf(cp);
  if ((next & VS16) === VS16) {
    if (cls & STARTS_PRESENTATION) return [(next & 0b1011_0000_0000_0000) === 0b1001_0000_0000_0000 ? 0 : 2, PRESENTATION];
    next = DEFAULT;
  }
  if (cp <= 0xa0) return cp === 0x0a ? [1, LINE_FEED] : cp === 0x0d && next === LINE_FEED ? [0, DEFAULT] : [1, DEFAULT];
  if (next === DEFAULT) return lookup(cp, cls);
  if (cp === 0xfe0f) return [0, (next & 0b1001_0000_0000_0000) === 0b0001_0000_0000_0000 ? next | VS16 : VS16];
  if (cp === 0xfe01) return [0, VS1_2_3];
  if (cp === 0xfe0e) return [0, VS15];
  if ((next & VS15) === VS15) {
    if (cls & TEXT_PRESENTATION) return [1, DEFAULT];
    next &= ~VS15;
  }
  if ((next & VS1_2_3) === VS1_2_3) {
    if (QUOTES.has(cp)) return [2, DEFAULT];
    next &= ~VS1_2_3;
  }
  if (next === MODIFIER && cls & MODIFIER_BASE) return [0, PRESENTATION];
  if ((next === INDICATOR || next === INDICATORS) && isIndicator(cp)) return [1, INDICATORS];
  if (JOINS_EMOJI.has(next) && cp === 0x200d) return [0, ZWJ];
  if (next === ZWJ && cp === 0x20e3) return [0, KEYCAP_ZWJ];
  if (next === ZWJ && isIndicator(cp)) return [1, INDICATOR_ZWJ];
  if ((next === INDICATOR_ZWJ || next === ODD_INDICATOR_ZWJ) && isIndicator(cp)) return [-1, EVEN_INDICATOR_ZWJ];
  if (next === EVEN_INDICATOR_ZWJ && isIndicator(cp)) return [3, ODD_INDICATOR_ZWJ];
  if (next === ZWJ && isModifier(cp)) return [0, MODIFIER];
  if (next === ZWJ && cp === 0xe007f) return [0, TAG_END];
  const letters = next === TAG_END ? 0 : TAG_LETTERS.indexOf(next) + 1;
  const digits = TAG_DIGITS.indexOf(next) + 1;
  if (cp >= 0xe0061 && cp <= 0xe007a && (next === TAG_END || (letters >= 1 && letters <= 5))) return [0, /** @type {number} */ (TAG_LETTERS[letters])];
  if (cp >= 0xe0030 && cp <= 0xe0039) {
    if (next === TAG_END || (letters >= 1 && letters <= 4)) return [0, /** @type {number} */ (TAG_DIGITS[0])];
    if (digits === 1 || digits === 2) return [0, /** @type {number} */ (TAG_DIGITS[digits])];
  }
  if (cp === 0x1f3f4 && (letters >= 3 || digits === 3)) return [0, PRESENTATION];
  if (next === ZWJ && cls & EMOJI) return [0, PRESENTATION];
  return lookup(cp, cls);
}

const CONTROL = /\p{Cc}/u;
const PRINTABLE_ASCII = /^[\x20-\x7e]*$/u;

/** Cells one grapheme cluster takes. @param {string} grapheme */
function clusterWidth(grapheme) {
  if (CONTROL.test(grapheme)) return 0;
  const points = Array.from(grapheme, (c) => /** @type {number} */ (c.codePointAt(0)));
  let [cells, next, marks] = [0, DEFAULT, 0];
  for (let index = points.length - 1; index >= 0; index -= 1) {
    const cp = /** @type {number} */ (points[index]);
    if (cp === 0xff9e || cp === 0xff9f) marks += 1;
    const [add, state] = step(cp, next);
    cells += add;
    next = state;
  }
  return Math.max(cells, 0) + marks;
}

/** Cells `text` takes in the terminal. @param {string} text */
export function width(text) {
  if (PRINTABLE_ASCII.test(text)) return text.length;
  let cells = 0;
  if (ONE_CLUSTER_EACH.test(text)) {
    for (const c of text) cells += classOf(/** @type {number} */ (c.codePointAt(0))) & ALONE;
    return cells;
  }
  for (const grapheme of graphemes(text)) cells += clusterWidth(grapheme);
  return cells;
}

/** The longest start (or end) of `text` in at most `max` cells, and its width. @param {string} text @param {number} max @param {boolean} [fromEnd] */
export function takeWidth(text, max, fromEnd = false) {
  if (Number.isInteger(max) && max > 0 && PRINTABLE_ASCII.test(text)) {
    const used = Math.min(max, text.length);
    return { text: fromEnd ? text.slice(text.length - used) : text.slice(0, used), used };
  }
  const parts = graphemes(text);
  if (fromEnd) parts.reverse();
  let used = 0;
  const kept = [];
  for (const part of parts) {
    const cells = clusterWidth(part);
    if (used + cells > max) break;
    used += cells;
    kept.push(part);
  }
  if (fromEnd) kept.reverse();
  return { text: kept.join(""), used };
}

/** Cut to `cells`, ending in "…" when anything was removed. @param {string} text @param {number} cells */
export function truncate(text, cells) {
  if (width(text) <= cells) return text;
  if (cells === 0) return "";
  return `${trimEnd(takeWidth(text, cells - 1).text)}…`;
}

const VIEW = new DataView(new ArrayBuffer(8));
const MASK64 = (1n << 64n) - 1n;

/**
 * `x` with `digits` decimals as Rust's `{:.digits}` writes it: from the exact
 * value of the double, a tie to the even digit. `Number.toFixed` breaks a tie
 * upwards, so 1.25 would read 1.3 where the terminal says 1.2.
 * @param {number} x
 * @param {number} digits
 */
export function fixed(x, digits) {
  VIEW.setFloat64(0, Math.abs(x));
  const bits = VIEW.getBigUint64(0);
  const exponent = Number((bits >> 52n) & 0x7ffn);
  const fraction = bits & ((1n << 52n) - 1n);
  const mantissa = exponent === 0 ? fraction : fraction | (1n << 52n);
  const shift = (exponent === 0 ? 1 : exponent) - 1075;
  const scale = 10n ** BigInt(digits);
  let units;
  if (shift >= 0) {
    units = (mantissa << BigInt(shift)) * scale;
  } else {
    const numerator = mantissa * scale;
    const denominator = 1n << BigInt(-shift);
    units = numerator / denominator;
    const twice = (numerator % denominator) * 2n;
    if (twice > denominator || (twice === denominator && units % 2n === 1n)) units += 1n;
  }
  const text = units.toString().padStart(digits + 1, "0");
  const whole = digits === 0 ? text : `${text.slice(0, -digits)}.${text.slice(-digits)}`;
  return x < 0 ? `-${whole}` : whole;
}

/** Compact age: `3s 18m 3h57 12h 1d3h 1d12h 12d`. Four cells at most, and five from `1d10h` to `9d23h`. @param {number} ms */
export function age(ms) {
  const s = Math.floor(Math.max(0, ms) / 1000);
  const two = (/** @type {number} */ n) => String(n).padStart(2, "0");
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 36_000) return `${Math.floor(s / 3600)}h${two(Math.floor(s / 60) % 60)}`;
  if (s < 86_400) return `${Math.floor(s / 3600)}h`;
  if (s < 864_000 && s % 86_400 >= 3600) return `${Math.floor(s / 86_400)}d${Math.floor((s % 86_400) / 3600)}h`;
  return `${Math.min(Math.floor(s / 86_400), 999)}d`;
}

/** The cells of a column of ages: its widest age, and at least 4. @param {Iterable<number>} ages */
export function ageCells(ages) {
  let cells = 4;
  for (const ms of ages) cells = Math.max(cells, age(ms).length);
  return cells;
}

/** Token counts: `900 3.1k 64k 1.25M`. @param {number} value */
export function tokens(value) {
  if (value < 1_000) return String(value);
  if (value < 9_950) return `${fixed(value / 1e3, 1)}k`;
  if (value < 999_500) return `${fixed(value / 1e3, 0)}k`;
  if (value < 9_995_000) return `${fixed(value / 1e6, 2)}M`;
  if (value < 99_950_000) return `${fixed(value / 1e6, 1)}M`;
  return `${fixed(value / 1e6, 0)}M`;
}

/** Whole-number digits with thousands separators from five digits. @param {string} digits */
export function groupedDigits(digits) {
  const long = digits.length > 4;
  let grouped = "";
  Array.from(digits).forEach((c, index) => {
    if (long && index > 0 && (digits.length - index) % 3 === 0) grouped += ",";
    grouped += c;
  });
  return grouped;
}

/** Keep partial readings distinct from empty and full after rounding.
 * @param {string} rounded @param {boolean} partial
 */
export function wholePercent(rounded, partial) {
  if (partial && rounded === "0") return "<1%";
  if (partial && rounded === "100") return ">99%";
  return `${rounded}%`;
}

/** Context from two counts and a positive capacity, rounded once, ties to even.
 * @param {number} used
 * @param {number} capacity
 * @param {"cell" | "full"} form
 */
export function contextShare(used, capacity, form) {
  const scaled = BigInt(used) * 100n;
  const windowSize = BigInt(capacity);
  const twice = 2n * (scaled % windowSize);
  let percent = scaled / windowSize;
  if (twice > windowSize || (twice === windowSize && percent % 2n === 1n)) percent += 1n;
  if (percent === 100n && used > capacity) return form === "cell" ? ">1×" : ">100%";
  if (form === "cell" && percent >= 1000n) return ">9×";
  return wholePercent(String(percent), used > 0 && used < capacity);
}

/** @param {number} value */
export const outTokens = (value) => (value >= 1_000_000 ? `+${fixed(value / 1e6, 1)}M` : `+${tokens(value)}`);

/** Memory: `95M 1.1G`. @param {number} value */
export function bytes(value) {
  const mb = value / (1024 * 1024);
  if (value > 0 && value < 1024) return "<1K";
  if (mb < 1 && value > 0) return `${Math.floor(value / 1024)}K`;
  if (mb < 1000) return `${fixed(mb, 0)}M`;
  return `${fixed(mb / 1024, 1)}G`;
}

/** The snapshot's CPU figures are f32 in the terminal; it rounds that value. @param {number} value */
export const f32 = (value) => Math.fround(value);

/** A CPU percentage without its unit. @param {number} value */
export function percent(value) {
  const v = Math.max(f32(value), 0);
  if (v > 0 && v < 0.05) return "<0.1";
  return v < 99.95 ? fixed(v, 1) : fixed(v, 0);
}

/** @param {number | null} cpu An f32. */
export const cpuText = (cpu) => (cpu === null ? "—" : `${percent(cpu)}%`);

/** `claude-opus-5-5` → `opus-5.5`; dates drop, `[1m]` stays. @param {string} model */
export function shortModel(model) {
  const cleaned = clean(model);
  const bracket = cleaned.indexOf("[");
  let base = bracket === -1 ? cleaned : cleaned.slice(0, bracket);
  const suffix = bracket === -1 ? "" : cleaned.slice(bracket);
  if (base.startsWith("claude-")) base = base.slice("claude-".length);
  const parts = base.split("-").filter((part) => !/^[0-9]{8}$/.test(part));
  const numeric = (/** @type {string | undefined} */ part) => part !== undefined && /^[0-9]{1,2}$/.test(part);
  const out = [];
  for (let index = 0; index < parts.length; ) {
    const part = /** @type {string} */ (parts[index]);
    if (numeric(part) && numeric(parts[index + 1])) {
      out.push(`${part}.${parts[index + 1]}`);
      index += 2;
    } else {
      out.push(part);
      index += 1;
    }
  }
  return `${out.join("-")}${suffix}`;
}

/** @param {string | null} effort */
export function shortEffort(effort) {
  const value = said(effort);
  if (value === "medium") return "med";
  if (value === "minimal") return "min";
  return value;
}

/** @type {Readonly<Record<string, string | null>>} */
const SURFACES = {
  cli: null,
  tui: null,
  terminal: null,
  "t3-code": "T3 Code",
  t3code: "T3 Code",
  t3: "T3 Code",
  vscode: "VS Code",
  "vs-code": "VS Code",
  "claude-vscode": "VS Code",
  "vscode-extension": "VS Code",
  exec: "exec",
  "app-server": "app-server",
  app_server: "app-server",
  appserver: "app-server",
  mcp: "MCP",
  desktop: "Desktop",
  "claude-desktop": "Desktop",
  "codex-desktop": "Desktop",
  jetbrains: "JetBrains",
  workflow: "workflow",
  background: "background",
};

/** A surface as the SURFACE column shows it: its tag, `CLI` for a terminal, null while unknown. @param {string | null} surface */
export function surfaceText(surface) {
  const raw = said(surface);
  if (raw === null) return null;
  const lower = raw.toLowerCase();
  if (Object.hasOwn(SURFACES, lower)) return SURFACES[lower] ?? "CLI";
  if (lower.startsWith("sdk")) return "SDK";
  return truncate(raw, 12);
}

/** @type {Readonly<Record<string, string>>} */
const TOOLS = {
  commandExecution: "shell",
  fileChange: "edit",
  mcpToolCall: "mcp",
  dynamicToolCall: "tool",
  webSearch: "web",
  imageView: "image",
  collabAgentToolCall: "agent",
};

/** `mcp__server__tool` → `server·tool`; Codex item types → short verbs. @param {string} tool */
export function toolLabel(tool) {
  const name = lineOf(tool);
  if (name.startsWith("mcp__")) {
    const parts = name.slice(5).split("__").filter((part) => part !== "");
    if (parts.length >= 2) return `${parts[0]}·${parts[parts.length - 1]}`;
  }
  return Object.hasOwn(TOOLS, name) ? /** @type {string} */ (TOOLS[name]) : name;
}

/** ASCII letters folded, as Rust's eq_ignore_ascii_case compares. @param {string} text */
const foldAscii = (text) => text.replace(/[A-Z]/g, (letter) => letter.toLowerCase());

/** A path with the home shortened to `~`. @param {string} path @param {string | null} home */
export function shortPath(path, home) {
  let shown = clean(path);
  if (home !== null && home !== "") {
    const trimmed = home.replace(/[/\\]+$/u, "");
    // Windows paths compare without case: a provider can write the drive
    // letter in either case.
    const windows = trimmed.includes("\\");
    const same = (/** @type {string} */ a, /** @type {string} */ b) => (windows ? foldAscii(a) === foldAscii(b) : a === b);
    const rest = shown.slice(trimmed.length);
    if (same(shown, trimmed)) shown = "~";
    else if (shown.length > trimmed.length && same(shown.slice(0, trimmed.length), trimmed) && /^[/\\]/u.test(rest)) {
      shown = `~${rest}`;
    }
  }
  return shown;
}

const SPINNER = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const encoder = new TextEncoder();

/** A working row's spinner frame at `atMs`, its phase taken from its row id. @param {string} rowId @param {number} atMs */
export function spinner(rowId, atMs) {
  let hash = 0n;
  for (const byte of encoder.encode(rowId)) hash = ((hash ^ BigInt(byte)) * 0x0100000001b3n) & MASK64;
  const frame = ((BigInt(Math.floor(atMs / 100)) + hash) & MASK64) % BigInt(SPINNER.length);
  return /** @type {string} */ (SPINNER[Number(frame)]);
}

/**
 * HH:MM:SS in local time, as the terminal view's top bar writes it.
 * @param {number} ms Unix epoch milliseconds.
 * @param {(ms: number) => number} offsetMinutes The local time's offset from UTC at an instant.
 */
export function clock(ms, offsetMinutes) {
  const seconds = Math.floor(ms / 1000) + offsetMinutes(ms) * 60;
  const day = ((seconds % 86_400) + 86_400) % 86_400;
  const two = (/** @type {number} */ n) => String(n).padStart(2, "0");
  return `${two(Math.floor(day / 3600))}:${two(Math.floor(day / 60) % 60)}:${two(day % 60)}`;
}

/** `count one` or `count many`. @param {number} count @param {string} one @param {string} many */
export const plural = (count, one, many) => `${count} ${count === 1 ? one : many}`;
