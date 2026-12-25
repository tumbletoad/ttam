// The page runs under a policy with Trusted Types and no inline script or
// style, and its colours come only from the theme the server writes. This
// lint keeps web/ from relying on what that policy forbids.
import assert from "node:assert/strict";
import { readFileSync, readdirSync } from "node:fs";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { ROOT } from "./fakes.js";

const SELF = fileURLToPath(import.meta.url);
const WEB = join(ROOT, "web");

/** @type {[string, RegExp][]} */
const EVERYWHERE = [
  ["innerHTML", /\binnerHTML\b/],
  ["outerHTML", /\bouterHTML\b/],
  ["insertAdjacentHTML", /\binsertAdjacentHTML\b/],
  ["document.write", /\.\s*write(?:ln)?\s*\(|["'`]write(?:ln)?["'`]/],
  ["eval", /\beval\b/],
  ["new Function", /\bFunction\b|\.\s*constructor\b|["'`]constructor["'`]/],
  ["code in a string", /\bset(?:Timeout|Interval)\s*\(\s*["'`]/],
  ["setAttribute('style'", /\bsetAttribute(?:NS)?\s*\([^)]*["'`]style["'`]/i],
  ["an HTML parser", /\b(?:parseFromString|createContextualFragment|srcdoc)\b/],
  ["a script element", /\bcreateElement(?:NS)?\s*\([^)]*["'`]script["'`]/i],
  ["a computed global", /\b(?:document|window|globalThis|self)\s*(?:\?\.)?\s*\[/],
  ["trustedTypes", /\btrustedTypes\b/],
  ["javascript:", /javascript:/i],
  ["a raw hex colour", /#[0-9a-f]{3,8}\b/i],
  ["a raw colour function", /\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color|color-mix)\s*\(/i],
];

/** @type {[string, RegExp][]} */
const IN_HTML = [
  ["an inline script", /<script\b(?![^>]*\bsrc\s*=)[^>]*>|<script\b[^>]*>\s*[^<\s]/i],
  ["a style element", /<style\b/i],
  ["a style attribute", /<[^>]+[\s/]style\s*=/i],
  ["an event handler attribute", /<[^>]+[\s/]on[a-z]+\s*=/i],
];

/**
 * What the policy forbids in one file of web/.
 * @param {string} name
 * @param {string} text
 * @returns {string[]}
 */
export function lint(name, text) {
  const rules = name.endsWith(".html") ? [...EVERYWHERE, ...IN_HTML] : EVERYWHERE;
  return rules.filter(([, rule]) => rule.test(text)).map(([what]) => `${name}: ${what}`);
}

/** @param {string} dir @returns {string[]} */
function files(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const path = join(dir, entry.name);
    return entry.isDirectory() ? files(path) : [path];
  });
}

test("nothing in web/ relies on what the page's policy forbids", () => {
  const checked = files(WEB).filter((path) => path !== SELF);
  assert.ok(checked.some((path) => path.endsWith("client.js")));
  const found = checked.flatMap((path) => lint(relative(ROOT, path), readFileSync(path, "utf8")));
  assert.deepEqual(found, []);
});

test("each rule bites", () => {
  /** @type {[string, string, string][]} */
  const samples = [
    ["a.js", "node.innerHTML = text;", "innerHTML"],
    ["a.js", "node.outerHTML = text;", "outerHTML"],
    ["a.js", 'node.insertAdjacentHTML("beforeend", text);', "insertAdjacentHTML"],
    ["a.js", "document.write(text);", "document.write"],
    ["a.js", "eval(text);", "eval"],
    ["a.js", 'const f = new Function("return 1");', "new Function"],
    ["a.js", 'node.setAttribute("style", "x");', "setAttribute('style'"],
    ["a.js", "window.trustedTypes.createPolicy();", "trustedTypes"],
    ["a.js", 'link.href = "javascript:void 0";', "javascript:"],
    ["a.css", ".row { fill: #e07a50; }", "a raw hex colour"],
    ["a.js", 'node.style.setProperty("--x", "rgb(1 2 3)");', "a raw colour function"],
    ["a.html", "<script>start()</script>", "an inline script"],
    ["a.html", '<script type="module">start()</script>', "an inline script"],
    ["a.html", "<style>p{}</style>", "a style element"],
    ["a.html", '<p style="x">', "a style attribute"],
    ["a.html", '<p onclick="x">', "an event handler attribute"],
    ["a.js", 'sink["write"](text);', "document.write"],
    ["a.js", "const d = document; d.writeln(text);", "document.write"],
    ["a.js", "(0, eval)(text);", "eval"],
    ["a.js", "globalThis.eval?.(text);", "eval"],
    ["a.js", "Reflect.construct(Function, [text]);", "new Function"],
    ["a.js", "(async () => {}).constructor(text);", "new Function"],
    ["a.js", 'setTimeout("start()", 0);', "code in a string"],
    ["a.js", "setInterval(`start()`, 10);", "code in a string"],
    ["a.js", 'node.setAttributeNS(null, "style", text);', "setAttribute('style'"],
    ["a.js", "new DOMParser().parseFromString(text, type);", "an HTML parser"],
    ["a.js", "range.createContextualFragment(text);", "an HTML parser"],
    ["a.js", 'frame.srcdoc = "<p>";', "an HTML parser"],
    ["a.js", 'const s = document.createElement("script");', "a script element"],
    ["a.js", 'const open = window["open"];', "a computed global"],
    ["a.js", "globalThis?.[name];", "a computed global"],
    ["a.html", '<p/onclick="x()">', "an event handler attribute"],
    ["a.html", '<p/style="x">', "a style attribute"],
  ];
  for (const [name, text, what] of samples) {
    assert.deepEqual(lint(name, text), [`${name}: ${what}`], text);
  }
  assert.deepEqual(lint("a.html", '<script type="module" src="page.js"></script>'), []);
  assert.deepEqual(lint("a.js", 'location.hash = "#token=" + token;'), []);
});

test("words that only a screen reader gets are never copied", () => {
  const rules = files(WEB)
    .filter((path) => path.endsWith(".css"))
    .flatMap((path) => readFileSync(path, "utf8").match(/[^{}]+\{[^{}]*\}/g) ?? []);
  const unseen = rules.filter((rule) => rule.includes("clip-path: inset(50%)"));
  assert.ok(unseen.length > 0);
  for (const rule of unseen) assert.match(rule, /\suser-select: none;/);
});
