// Writes web/wire.d.ts (the page's types) and web/wire-schema.js (the schemas
// the reader checks against) from the JSON Schema files, so neither can drift
// from the wire contract. Run from anywhere: node web/tools/gen-wire.mjs
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..", "..");

/** Each source and the type name of its root, if the root is a type. */
export const SOURCES = [
  { path: "schemas/snapshot-v8.schema.json", root: "Snapshot" },
  { path: "schemas/lines-v8.schema.json", root: "Line" },
  { path: "web/api.schema.json", root: null },
];

export const OUTPUTS = { dts: "web/wire.d.ts", schema: "web/wire-schema.js" };

const ANNOTATIONS = new Set(["$schema", "$id", "$defs", "$comment", "title", "description", "examples"]);
const ASSERTIONS = new Set([
  "$ref",
  "anyOf",
  "not",
  "type",
  "const",
  "enum",
  "properties",
  "required",
  "additionalProperties",
  "items",
  "minItems",
  "maxItems",
  "minLength",
  "maxLength",
  "pattern",
  "minimum",
  "maximum",
]);
const TYPES = new Set(["string", "integer", "number", "boolean", "null", "object", "array"]);
/** Keywords a string branch of an open enum may carry besides `type`. */
const STRING_CHECKS = new Set(["pattern", "minLength", "maxLength"]);
const LONGEST_TUPLE = 8;

/**
 * @param {{path: string, root: string | null}[]} sources
 * @param {(path: string) => string} readText
 * @returns {{path: string, root: string | null, doc: any}[]}
 */
export function load(sources = SOURCES, readText = (path) => readFileSync(join(ROOT, path), "utf8")) {
  return sources.map((source) => ({ ...source, doc: JSON.parse(readText(source.path)) }));
}

/**
 * The two generated files' text.
 * @param {{path: string, root: string | null, doc: any}[]} loaded
 * @returns {{dts: string, schema: string}}
 */
export function generate(loaded) {
  /** @type {Map<string, {path: string, root: string | null, doc: any}>} */
  const byId = new Map();
  for (const source of loaded) {
    const id = source.doc.$id;
    if (typeof id !== "string") throw new Error(`${source.path}: no $id`);
    byId.set(id, source);
  }

  /** Type name by absolute reference, and absolute reference by type name. */
  const names = new Map();
  const refs = new Map();
  const name = (/** @type {string} */ ref, /** @type {string} */ typeName) => {
    if (refs.has(typeName)) throw new Error(`two schemas define the type ${typeName}`);
    names.set(ref, typeName);
    refs.set(typeName, ref);
  };
  for (const [id, source] of byId) {
    if (source.root !== null) name(`${id}#`, source.root);
    for (const def of Object.keys(source.doc.$defs ?? {})) name(`${id}#/$defs/${def}`, def);
  }

  /** @param {string} ref @param {string} base */
  const absolute = (ref, base) => {
    const target = resolve(ref, base);
    if (!names.has(target)) throw new Error(`unresolved $ref ${ref} in ${base}`);
    return target;
  };

  /**
   * Checks one schema node and returns its runtime form: refs made absolute,
   * annotations dropped. A `typed` node must say what type it gives; a
   * `not` only constrains.
   * @param {any} node @param {string} base @param {string} at @param {boolean} [typed]
   * @returns {any}
   */
  const lower = (node, base, at, typed = true) => {
    if (node === null || typeof node !== "object" || Array.isArray(node)) {
      throw new Error(`${at}: a schema must be an object`);
    }
    const keys = Object.keys(node);
    for (const key of keys) {
      if (!ANNOTATIONS.has(key) && !ASSERTIONS.has(key)) {
        throw new Error(`${at}: unknown schema keyword ${JSON.stringify(key)}`);
      }
    }
    const asserted = keys.filter((key) => ASSERTIONS.has(key));
    for (const alone of ["$ref", "anyOf"]) {
      if (asserted.includes(alone) && asserted.length > 1) {
        throw new Error(`${at}: ${alone} beside ${asserted.filter((k) => k !== alone).join(", ")}`);
      }
    }
    if (typed && !["$ref", "anyOf", "type", "const", "enum"].some((key) => key in node)) {
      throw new Error(`${at}: no $ref, anyOf, type, const or enum to type it by`);
    }
    for (const type of [node.type ?? []].flat()) {
      if (!TYPES.has(type)) throw new Error(`${at}: unknown type ${JSON.stringify(type)}`);
    }
    for (const value of [...(node.enum ?? []), ...("const" in node ? [node.const] : [])]) {
      if (value !== null && typeof value === "object") throw new Error(`${at}: only primitive const and enum values`);
    }
    /** @type {Record<string, any>} */
    const out = {};
    for (const key of asserted) {
      const value = node[key];
      switch (key) {
        case "$ref":
          out.$ref = absolute(value, base);
          break;
        case "anyOf":
          out.anyOf = value.map((/** @type {any} */ branch, /** @type {number} */ i) =>
            lower(branch, base, `${at}/anyOf/${i}`, typed),
          );
          break;
        case "not":
          out.not = lower(value, base, `${at}/not`, false);
          break;
        case "items":
        case "additionalProperties":
          out[key] = lower(value, base, `${at}/${key}`, typed);
          break;
        case "properties":
          out.properties = Object.fromEntries(
            Object.entries(value).map(([prop, sub]) => [prop, lower(sub, base, `${at}/properties/${prop}`, typed)]),
          );
          break;
        default:
          out[key] = value;
      }
    }
    return out;
  };

  /** @type {Record<string, any>} */
  const documents = {};
  for (const [id, source] of byId) {
    const { doc } = source;
    /** @type {Record<string, any>} */
    const lowered = {};
    if (source.root !== null) Object.assign(lowered, lower(doc, id, source.path));
    else {
      for (const key of Object.keys(doc)) {
        if (ASSERTIONS.has(key)) throw new Error(`${source.path}: a root schema without a type name in SOURCES`);
        if (!ANNOTATIONS.has(key)) throw new Error(`${source.path}: unknown schema keyword ${JSON.stringify(key)}`);
      }
    }
    lowered.$defs = Object.fromEntries(
      Object.entries(doc.$defs ?? {}).map(([def, node]) => [def, lower(node, id, `${source.path}#/$defs/${def}`)]),
    );
    documents[id] = lowered;
  }

  const ts = new TypeWriter(byId, names);
  const header = `Generated by web/tools/gen-wire.mjs from ${loaded.map((s) => s.path).join(", ")}. Do not edit: run \`node web/tools/gen-wire.mjs\`.`;
  const dts = [`// ${header}`, ""];
  for (const [ref, typeName] of names) {
    const node = ts.node(ref);
    if (typeof node.description === "string") dts.push(comment(node.description, ""));
    dts.push(`export type ${typeName} = ${ts.type(node, "")};`, "");
  }
  dts.push("/** Every named type, for the reader to look up by name. */", "export interface Wire {");
  for (const typeName of refs.keys()) dts.push(`  ${typeName}: ${typeName};`);
  dts.push("}", "");

  const schema = [
    `// ${header}`,
    "",
    "/** The schema documents by $id, with every $ref absolute. */",
    `/** @type {Readonly<Record<string, import("./reader.js").SchemaNode>>} */`,
    `export const documents = ${JSON.stringify(documents, null, 2)};`,
    "",
    "/** The absolute reference of every type in wire.d.ts. */",
    `/** @type {Readonly<Record<keyof import("./wire.js").Wire, string>>} */`,
    `export const refs = ${JSON.stringify(Object.fromEntries(refs), null, 2)};`,
    "",
  ];
  return { dts: dts.join("\n"), schema: schema.join("\n") };
}

/** The absolute form of `ref` read in the document `base`. @param {string} ref @param {string} base */
function resolve(ref, base) {
  const url = new URL(ref, base);
  const pointer = decodeURIComponent(url.hash.slice(1));
  url.hash = "";
  return `${url.href}#${pointer}`;
}

/** @param {string} text @param {string} indent */
function comment(text, indent) {
  return `${indent}/** ${text.replaceAll("*/", "*\\/").replace(/\s*\n\s*/g, " ")} */`;
}

class TypeWriter {
  /**
   * @param {Map<string, {doc: any}>} byId
   * @param {Map<string, string>} names
   */
  constructor(byId, names) {
    this.byId = byId;
    this.names = names;
  }

  /** The source node (annotations kept) of an absolute reference. @param {string} ref */
  node(ref) {
    const [id, pointer] = ref.split("#");
    const { doc } = /** @type {{doc: any}} */ (this.byId.get(id));
    return pointer === "" ? doc : doc.$defs[pointer.slice("/$defs/".length)];
  }

  /** @param {any} node @param {string} base */
  ref(node, base) {
    return /** @type {string} */ (this.names.get(resolve(node.$ref, base)));
  }

  /**
   * The TypeScript type of a node; `base` resolves its refs.
   * @param {any} node @param {string} indent @param {string} [base]
   * @returns {string}
   */
  type(node, indent, base = this.base(node)) {
    if (node.$ref !== undefined) return this.ref(node, base);
    if (node.anyOf !== undefined) {
      const open = openEnum(node.anyOf);
      if (open !== null) return [...open.map((v) => JSON.stringify(v)), "(string & {})"].join(" | ");
      return node.anyOf.map((/** @type {any} */ branch) => this.type(branch, indent, base)).join(" | ");
    }
    if ("const" in node) return JSON.stringify(node.const);
    if (node.enum !== undefined) return node.enum.map((/** @type {unknown} */ v) => JSON.stringify(v)).join(" | ");
    return [node.type]
      .flat()
      .map((/** @type {string} */ type) => {
        switch (type) {
          case "integer":
          case "number":
            return "number";
          case "object":
            return this.object(node, indent, base);
          case "array":
            return this.array(node, indent, base);
          default:
            return type;
        }
      })
      .join(" | ");
  }

  /** @param {any} node @param {string} indent @param {string} base */
  object(node, indent, base) {
    const inner = `${indent}  `;
    const required = new Set(node.required ?? []);
    const lines = ["{"];
    for (const [prop, sub] of Object.entries(node.properties ?? {})) {
      if (typeof sub.description === "string") lines.push(comment(sub.description, inner));
      const key = /^[A-Za-z_$][\w$]*$/.test(prop) ? prop : JSON.stringify(prop);
      const optional = required.has(prop) ? "" : "?";
      lines.push(`${inner}readonly ${key}${optional}: ${this.type(sub, inner, base)};`);
    }
    if (node.additionalProperties !== undefined) {
      lines.push(`${inner}readonly [key: string]: ${this.type(node.additionalProperties, inner, base)};`);
    }
    lines.push(`${indent}}`);
    return lines.join("\n");
  }

  /** @param {any} node @param {string} indent @param {string} base */
  array(node, indent, base) {
    let item = node.items === undefined ? "unknown" : this.type(node.items, indent, base);
    if (/[|&]/.test(item) && !item.startsWith("{")) item = `(${item})`;
    const length = node.minItems;
    if (length !== undefined && length === node.maxItems && length <= LONGEST_TUPLE) {
      return `readonly [${Array.from({ length }, () => item).join(", ")}]`;
    }
    // `readonly` binds to the array literal next to it, so an item that is
    // itself a readonly array or tuple needs its own brackets.
    return `readonly ${item.startsWith("readonly ") ? `(${item})` : item}[]`;
  }

  /** The $id of the document a source node sits in. @param {any} node */
  base(node) {
    for (const [id, { doc }] of this.byId) {
      if (doc === node || Object.values(doc.$defs ?? {}).includes(node)) return id;
    }
    throw new Error("a node outside every document");
  }
}

/**
 * The known values when `branches` is an open enum: an enum of strings and a
 * plain string.
 * @param {any[]} branches
 * @returns {string[] | null}
 */
function openEnum(branches) {
  if (branches.length !== 2) return null;
  const known = branches.find((b) => Object.keys(b).every((k) => k === "enum" || ANNOTATIONS.has(k)) && "enum" in b);
  const open = branches.find(
    (b) => b.type === "string" && Object.keys(b).every((k) => k === "type" || STRING_CHECKS.has(k) || ANNOTATIONS.has(k)),
  );
  if (known === undefined || open === undefined) return null;
  if (!known.enum.every((/** @type {unknown} */ v) => typeof v === "string")) return null;
  return known.enum;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { dts, schema } = generate(load());
  writeFileSync(join(ROOT, OUTPUTS.dts), dts);
  writeFileSync(join(ROOT, OUTPUTS.schema), schema);
}
