// Narrows what the server sent, from unknown to the types of wire.d.ts, by the
// schemas in wire-schema.js. A result holds only what was checked: a field
// the schema does not name is dropped, so nothing unchecked reaches the page.
import { documents, refs } from "./wire-schema.js";

/**
 * A node of the JSON Schema subset that web/tools/gen-wire.mjs accepts, with
 * every $ref absolute.
 * @typedef {object} SchemaNode
 * @property {string} [$id]
 * @property {Readonly<Record<string, SchemaNode>>} [$defs]
 * @property {string} [$ref]
 * @property {readonly SchemaNode[]} [anyOf]
 * @property {SchemaNode} [not]
 * @property {string | readonly string[]} [type]
 * @property {string | number | boolean | null} [const]
 * @property {readonly (string | number | boolean | null)[]} [enum]
 * @property {Readonly<Record<string, SchemaNode>>} [properties]
 * @property {readonly string[]} [required]
 * @property {SchemaNode} [additionalProperties]
 * @property {SchemaNode} [items]
 * @property {number} [minItems]
 * @property {number} [maxItems]
 * @property {number} [minLength]
 * @property {number} [maxLength]
 * @property {string} [pattern]
 * @property {number} [minimum]
 * @property {number} [maximum]
 */

/** @typedef {import("./wire.js").Wire} Wire */

/**
 * @template T
 * @typedef {{ ok: true, value: T } | { ok: false, error: string }} Read
 */

/**
 * `value` as the wire type `name`, or why it is not one.
 * @template {keyof Wire} K
 * @param {K} name
 * @param {unknown} value
 * @returns {Read<Wire[K]>}
 */
export function read(name, value) {
  const result = check(resolve(refs[name]), value, "$");
  // The schema behind `refs[name]` is the one wire.d.ts typed `Wire[name]` from.
  return /** @type {Read<Wire[K]>} */ (result);
}

/**
 * The body of GET /api/setup.
 * @param {string} text
 * @returns {Read<import("./wire.js").Setup>}
 */
export function readSetup(text) {
  const parsed = parse(text);
  return parsed.ok ? read("Setup", parsed.value) : parsed;
}

/**
 * One line of `ttam query` or `ttam stream`, or `null` for a line of a type
 * this version does not know, which a reader skips (docs/json-schema.md).
 * @param {string} text
 * @returns {Read<import("./wire.js").Line | null>}
 */
export function readLine(text) {
  const parsed = parse(text);
  if (!parsed.ok) return parsed;
  const type = isObject(parsed.value) ? parsed.value.type : undefined;
  if (typeof type === "string" && !lineTypes().has(type)) return { ok: true, value: null };
  return read("Line", parsed.value);
}

/** @type {Set<unknown> | null} */
let known = null;

/** The types of the lines this version knows, as the schema names them. */
function lineTypes() {
  known ??= new Set((resolve(refs.Line).anyOf ?? []).map((branch) => (branch.$ref === undefined ? undefined : resolve(branch.$ref).properties?.type?.const)));
  return known;
}

/**
 * The body of GET /api/snapshot: a snapshot line that answers no request.
 * @param {string} text
 * @returns {Read<import("./wire.js").SnapshotLine>}
 */
export function readSnapshotAnswer(text) {
  const parsed = parse(text);
  if (!parsed.ok) return parsed;
  const line = read("SnapshotLine", parsed.value);
  if (line.ok && line.value.id !== null) return { ok: false, error: "$.id: expected null" };
  return line;
}

/**
 * The body of a 200 answer to POST /api/end/offer.
 * @param {string} text
 * @returns {Read<import("./wire.js").EndOfferAnswer>}
 */
export function readEndOffer(text) {
  const parsed = parse(text);
  return parsed.ok ? read("EndOfferAnswer", parsed.value) : parsed;
}

/**
 * The body of a 200 answer to POST /api/end/confirm.
 * @param {string} text
 * @returns {Read<import("./wire.js").EndOutcome>}
 */
export function readEndOutcome(text) {
  const parsed = parse(text);
  return parsed.ok ? read("EndOutcome", parsed.value) : parsed;
}

/**
 * The Ttam-Waiting header of an answer to GET /api/snapshot.
 * @param {string} text
 * @returns {Read<import("./wire.js").Waiting>}
 */
export function readWaiting(text) {
  const parsed = parse(text);
  return parsed.ok ? read("Waiting", parsed.value) : parsed;
}

/**
 * The body of a refused request: its reason as a bare word.
 * @param {string} text
 * @returns {Read<import("./wire.js").Refusal>}
 */
export function readRefusal(text) {
  return read("Refusal", text);
}

/**
 * @param {string} text
 * @returns {Read<unknown>}
 */
function parse(text) {
  try {
    return { ok: true, value: JSON.parse(text) };
  } catch {
    return { ok: false, error: "not JSON" };
  }
}

/** @param {string} ref */
function resolve(ref) {
  const [id = "", pointer = ""] = ref.split("#");
  const doc = documents[id];
  const node = pointer === "" ? doc : doc?.$defs?.[pointer.slice("/$defs/".length)];
  if (node === undefined) throw new Error(`wire-schema.js has no ${ref}`);
  return node;
}

/** @type {Map<string, RegExp>} */
const patterns = new Map();

/** @param {string} source */
function pattern(source) {
  let compiled = patterns.get(source);
  if (compiled === undefined) {
    compiled = new RegExp(source, "u");
    patterns.set(source, compiled);
  }
  return compiled;
}

/**
 * @param {string} path
 * @param {string} problem
 * @returns {{ ok: false, error: string }}
 */
function fail(path, problem) {
  return { ok: false, error: `${path}: ${problem}` };
}

/**
 * @param {string} type
 * @param {unknown} value
 */
function isType(type, value) {
  switch (type) {
    case "null":
      return value === null;
    case "boolean":
      return typeof value === "boolean";
    case "string":
      return typeof value === "string";
    case "number":
      return typeof value === "number" && Number.isFinite(value);
    case "integer":
      return Number.isInteger(value);
    case "array":
      return Array.isArray(value);
    case "object":
      return isObject(value);
    default:
      return false;
  }
}

/**
 * @param {unknown} value
 * @returns {value is Readonly<Record<string, unknown>>}
 */
function isObject(value) {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/**
 * Checks `value` against `node` and returns a copy built from checked parts.
 * @param {SchemaNode} node
 * @param {unknown} value
 * @param {string} path
 * @returns {Read<unknown>}
 */
function check(node, value, path) {
  if (node.$ref !== undefined) return check(resolve(node.$ref), value, path);
  if (node.anyOf !== undefined) {
    for (const branch of node.anyOf) {
      const result = check(branch, value, path);
      if (result.ok) return result;
    }
    return fail(path, "matches no allowed alternative");
  }
  if (node.not !== undefined && check(node.not, value, path).ok) {
    return fail(path, "matches a forbidden form");
  }
  if (node.type !== undefined) {
    const types = typeof node.type === "string" ? [node.type] : node.type;
    if (!types.some((type) => isType(type, value))) return fail(path, `expected ${types.join(" or ")}`);
  }
  if ("const" in node && value !== node.const) return fail(path, `expected ${JSON.stringify(node.const)}`);
  if (node.enum !== undefined && !node.enum.some((allowed) => allowed === value)) {
    return fail(path, "not an allowed value");
  }
  if (typeof value === "string") {
    if (node.minLength !== undefined || node.maxLength !== undefined) {
      const length = [...value].length;
      if (length < (node.minLength ?? 0)) return fail(path, `shorter than ${node.minLength}`);
      if (length > (node.maxLength ?? Infinity)) return fail(path, `longer than ${node.maxLength}`);
    }
    if (node.pattern !== undefined && !pattern(node.pattern).test(value)) return fail(path, "does not match its pattern");
    return { ok: true, value };
  }
  if (typeof value === "number") {
    if (value < (node.minimum ?? -Infinity)) return fail(path, `below ${node.minimum}`);
    if (value > (node.maximum ?? Infinity)) return fail(path, `above ${node.maximum}`);
    return { ok: true, value };
  }
  if (Array.isArray(value)) {
    if (value.length < (node.minItems ?? 0)) return fail(path, `fewer than ${node.minItems} items`);
    if (value.length > (node.maxItems ?? Infinity)) return fail(path, `more than ${node.maxItems} items`);
    const items = node.items;
    if (items === undefined) return { ok: true, value: [] };
    const copy = [];
    for (const [index, item] of value.entries()) {
      const result = check(items, item, `${path}[${index}]`);
      if (!result.ok) return result;
      copy.push(result.value);
    }
    return { ok: true, value: copy };
  }
  if (isObject(value)) return object(node, value, path);
  return { ok: true, value };
}

/**
 * @param {SchemaNode} node
 * @param {Readonly<Record<string, unknown>>} value
 * @param {string} path
 * @returns {Read<unknown>}
 */
function object(node, value, path) {
  for (const name of node.required ?? []) {
    if (!Object.hasOwn(value, name)) return fail(path, `missing field ${name}`);
  }
  const properties = node.properties ?? {};
  const extra = node.additionalProperties;
  // Keys of a map come from the server, so "__proto__" must stay a key.
  /** @type {Record<string, unknown>} */
  const copy = extra === undefined ? {} : Object.create(null);
  for (const [key, sub] of Object.entries(properties)) {
    if (!Object.hasOwn(value, key)) continue;
    const result = check(sub, value[key], `${path}.${key}`);
    if (!result.ok) return result;
    copy[key] = result.value;
  }
  if (extra !== undefined) {
    for (const [key, item] of Object.entries(value)) {
      if (Object.hasOwn(properties, key)) continue;
      const result = check(extra, item, `${path}[${JSON.stringify(key)}]`);
      if (!result.ok) return result;
      copy[key] = result.value;
    }
  }
  return { ok: true, value: copy };
}
