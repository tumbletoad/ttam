// The terminal's own text for the page's tests: crates/ttam/tests/fixtures/web/cells.json,
// which crates/ttam/src/ui/web_cells.rs writes, with each case's snapshot and setup as
// the page reads them.
import assert from "node:assert/strict";
import { unseen } from "../cells.js";
import { read, readSetup } from "../reader.js";
import { SETUP, fixture } from "./fakes.js";

/** @type {any} */
export const CELLS = JSON.parse(fixture("crates/ttam/tests/fixtures/web/cells.json"));

/** @param {string} name */
export function snapshotOf(name) {
  const value = name.endsWith(".json") ? JSON.parse(fixture(`tests/fixtures/${name}`)) : CELLS.snapshots[name];
  const snapshot = read("Snapshot", value);
  assert.ok(snapshot.ok, `${name}: ${snapshot.ok ? "" : snapshot.error}`);
  return snapshot.value;
}

/** The case's setup: the demo's, with the case's pace and home. @param {any} at */
export function setupOf(at) {
  const setup = readSetup(SETUP);
  assert.ok(setup.ok);
  return { ...setup.value, home: at.home, interval_ms: at.interval_ms, stale_after_ms: at.stale_after_ms, quiet_after_ms: at.quiet_after_ms };
}

/**
 * Segments without the page's own flags for a screen reader, which the
 * terminal has no notion of; dom.test.js checks where they go.
 * @param {readonly import("../cells.js").Seg[]} segs
 */
export const plain = (segs) => segs.map((seg) => seg.filter((part, at) => at < 2 || !unseen(part)));
