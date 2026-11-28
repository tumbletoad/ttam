import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { OUTPUTS, ROOT, SOURCES, generate, load } from "../tools/gen-wire.mjs";

const committed = (/** @type {string} */ path) => readFileSync(join(ROOT, path), "utf8");

test("wire.d.ts and wire-schema.js are what the schemas generate", () => {
  const { dts, schema } = generate(load());
  const hint = "run `node web/tools/gen-wire.mjs` and commit the result";
  assert.equal(committed(OUTPUTS.dts), dts, `${OUTPUTS.dts} is out of date: ${hint}`);
  assert.equal(committed(OUTPUTS.schema), schema, `${OUTPUTS.schema} is out of date: ${hint}`);
});

test("an open enum keeps its known values and admits any string", () => {
  const loaded = load();
  const { dts } = generate(loaded);
  const known = (/** @type {string} */ path, /** @type {(doc: any) => any} */ at) => {
    const source = loaded.find((s) => s.path === path);
    assert.ok(source, path);
    return at(source.doc).anyOf[0].enum.map((/** @type {string} */ v) => JSON.stringify(v)).join(" | ");
  };
  const provider = known("schemas/snapshot-v8.schema.json", (d) => d.$defs.Provider);
  const refusal = known("web/api.schema.json", (d) => d.$defs.Refusal);
  assert.ok(dts.includes(`\nexport type Provider = ${provider} | (string & {});\n`), provider);
  assert.ok(dts.includes(`\nexport type Refusal = ${refusal} | (string & {});\n`), refusal);
});

/**
 * The sources with one schema document changed.
 * @param {string} path
 * @param {(doc: any) => void} change
 */
function changed(path, change) {
  return load(SOURCES, (source) => {
    const text = committed(source);
    if (source !== path) return text;
    const doc = JSON.parse(text);
    change(doc);
    return JSON.stringify(doc);
  });
}

test("a schema keyword the generator does not know fails it", () => {
  const cases = [
    ["schemas/snapshot-v8.schema.json", (/** @type {any} */ d) => (d.$defs.Home.additionalItems = false), /additionalItems/],
    ["schemas/snapshot-v8.schema.json", (/** @type {any} */ d) => (d.$defs.Usage.properties.input_tokens.format = "int64"), /format/],
    ["schemas/lines-v8.schema.json", (/** @type {any} */ d) => (d.$defs.Hello.dependentRequired = {}), /dependentRequired/],
    ["web/api.schema.json", (/** @type {any} */ d) => (d.propertyNames = {}), /propertyNames/],
  ];
  for (const [path, change, keyword] of /** @type {[string, (d: any) => void, RegExp][]} */ (cases)) {
    assert.throws(() => generate(changed(path, change)), keyword);
  }
});

test("a schema the generator cannot type fails it", () => {
  /** @type {[string, (d: any) => void, RegExp][]} */
  const cases = [
    ["schemas/snapshot-v8.schema.json", (d) => (d.$defs.Home.properties.id = { minLength: 1 }), /no \$ref, anyOf, type/],
    ["schemas/snapshot-v8.schema.json", (d) => (d.$defs.Agent.properties.kind.minLength = 1), /\$ref beside minLength/],
    ["schemas/snapshot-v8.schema.json", (d) => (d.$defs.Home.properties.provider.$ref = "#/$defs/Nowhere"), /unresolved/],
    ["schemas/snapshot-v8.schema.json", (d) => (d.$defs.Home.properties.label.type = "text"), /unknown type/],
    ["schemas/lines-v8.schema.json", (d) => (d.$defs.Snapshot = { type: "object" }), /two schemas define the type Snapshot/],
  ];
  for (const [path, change, error] of cases) {
    assert.throws(() => generate(changed(path, change)), error);
  }
});
