#!/usr/bin/env python3
"""Self-test for capture.py: no input value may reach a capture unchecked.

Runs with plain Python 3.10+ and the standard library only:

    python3 tools/debug/test_capture.py

A sentinel string goes into every input slot: transcript records, the session
registration, the statusline cache entry and the manifest inputs. The test
asserts that it never appears in the output. The sentinel is uppercase with an
underscore, so most slots reject it by their character set alone. Look-alikes
in each slot's own alphabet (a lowercase slug, digits, near-miss versions and
model IDs, absolute times) check that the slots also reject legal-looking
values. The end-to-end cases use a temporary Claude home and cache, never a
real one.
"""

from __future__ import annotations

import io
import json
import math
import os
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import capture  # noqa: E402

SENTINEL = "PRIVATE_FIXTURE_SENTINEL"
SLUG = "private-fixture-sentinel"
DIGITS = "31415926535"
SESSION = "99999999-8888-4777-8666-555555555555"
# Realistic absolute times, in November 2026.
REAL_STARTED_MS = 1_794_371_234_567
REAL_UPDATED_MS = REAL_STARTED_MS + 60_000


def leaks(value, sentinel: str = SENTINEL) -> bool:
    return sentinel.lower() in json.dumps(value).lower()


def sentinel_record() -> dict:
    """A transcript record with the sentinel in every slot, valid or not."""
    return {
        "type": SENTINEL, "subtype": SENTINEL, "effort": SENTINEL, "timestamp": SENTINEL,
        "isApiErrorMessage": SENTINEL, "isSidechain": SENTINEL, "isMeta": SENTINEL,
        "sessionId": SENTINEL, "agentId": SENTINEL, "parentAgentId": SENTINEL, SENTINEL: SENTINEL,
        "cwd": f"/home/{SENTINEL}", "gitBranch": SENTINEL, "version": SENTINEL,
        "message": {
            "id": SENTINEL, "model": SENTINEL, "role": SENTINEL, "type": SENTINEL,
            "stop_reason": SENTINEL, "effort": SENTINEL, SENTINEL: SENTINEL,
            "usage": {key: SENTINEL for key in capture.USAGE_KEYS} | {SENTINEL: 1, "service_tier": SENTINEL},
            "content": [
                {"type": "text", "text": SENTINEL},
                {"type": "tool_use", "name": SENTINEL, "input": {"command": SENTINEL}},
                {"type": SENTINEL, SENTINEL: SENTINEL},
            ],
        },
        "compactMetadata": {"trigger": SENTINEL, "preTokens": SENTINEL, "postTokens": SENTINEL,
                            SENTINEL: SENTINEL, "preservedSegment": {"text": SENTINEL}},
        "toolUseResult": {"stdout": SENTINEL},
    }


def sentinel_registration() -> dict:
    return {
        "pid": SENTINEL, "sessionId": SENTINEL, "cwd": f"/home/{SENTINEL}", "procStart": SENTINEL,
        "pidDomain": f"linux:{SENTINEL}:pid:[{SENTINEL}]", "kind": SENTINEL, "entrypoint": SENTINEL,
        "status": SENTINEL, "version": SENTINEL, "name": SENTINEL, "startedAt": SENTINEL,
        "statusUpdatedAt": SENTINEL, SENTINEL: SENTINEL,
    }


class SanitisingFunctions(unittest.TestCase):
    def test_record_slots(self):
        out = capture.sanitize_record(sentinel_record(), "real-session", capture.Mapper(), 0)
        self.assertFalse(leaks(out), out)
        # Enumerations and patterns fall back to placeholders, not to the value.
        self.assertEqual(out["type"], capture.OTHER)
        self.assertEqual(out["subtype"], capture.OTHER)
        self.assertEqual(out["effort"], capture.OTHER)
        message = out["message"]
        self.assertEqual(message["model"], capture.UNRECOGNISED_MODEL)
        self.assertEqual(message["role"], capture.OTHER)
        self.assertEqual(message["stop_reason"], capture.OTHER)
        self.assertEqual(message["usage"], {})
        self.assertEqual(out["compactMetadata"], {"trigger": capture.OTHER})
        self.assertNotIn("timestamp", out)

    def test_sentinel_in_a_known_shape_keeps_only_the_shape(self):
        # Strings where numbers belong, and numbers that are not counts.
        record = {"type": "assistant", "timestamp": f"2026-01-01T00:00:00Z{SENTINEL}",
                  "message": {"model": f"claude-opus-5-5-{SENTINEL}",
                              "usage": {"input_tokens": True, "output_tokens": 1.5, "cache_read_input_tokens": -1,
                                        "cache_creation_input_tokens": f"1{SENTINEL}"}},
                  "compactMetadata": {"trigger": "manual", "preTokens": f"{SENTINEL}", "postTokens": False}}
        out = capture.sanitize_record(record, "real-session", capture.Mapper(), 0)
        self.assertFalse(leaks(out), out)
        self.assertEqual(out["message"]["usage"], {})
        self.assertEqual(out["compactMetadata"], {"trigger": "manual"})

    def test_known_values_survive(self):
        record = {"type": "system", "subtype": "compact_boundary", "timestamp": "2026-01-01T00:00:10.000Z",
                  "sessionId": "real-session", "effort": "high",
                  "message": {"id": "msg_x", "model": "claude-opus-5-5[1m]", "role": "assistant",
                              "type": "message", "stop_reason": "end_turn",
                              "usage": {"input_tokens": 10, "output_tokens": 20}},
                  "compactMetadata": {"trigger": "auto", "preTokens": 2000, "postTokens": 1000}}
        out = capture.sanitize_record(record, "real-session", capture.Mapper(), 10_000)
        self.assertEqual(out["type"], "system")
        self.assertEqual(out["subtype"], "compact_boundary")
        self.assertEqual(out["sessionId"], capture.SYNTHETIC_SESSION)
        self.assertEqual(out["timestamp"], "2026-01-01T00:00:00.000Z")
        self.assertEqual(out["message"]["model"], "claude-opus-5-5[1m]")
        self.assertEqual(out["message"]["usage"], {"input_tokens": 10, "output_tokens": 20})
        self.assertEqual(out["compactMetadata"], {"trigger": "auto", "preTokens": 2000, "postTokens": 1000})
        for model in ("claude-haiku-4-5-20251001", "claude-3-5-sonnet-20241022", "<synthetic>"):
            self.assertEqual(capture.model_id(model), model)

    def test_registration_slots(self):
        clean, domain, same = capture.sanitize_registration(sentinel_registration(), 123, 456, 0)
        self.assertFalse(leaks(clean), clean)
        self.assertFalse(leaks(domain), domain)
        self.assertFalse(same)
        self.assertEqual(clean["procStart"], "not-a-number")
        self.assertEqual(clean["kind"], capture.OTHER)
        self.assertEqual(clean["version"], capture.UNRECOGNISED_VERSION)
        for prefix in (SENTINEL, f"{SENTINEL}:host", f"win32{SENTINEL}:host"):
            clean, domain, _ = capture.sanitize_registration({"pidDomain": prefix}, None, 456, 0)
            self.assertFalse(leaks(clean), clean)
            self.assertIsNone(domain)

    def test_registration_identity_relation(self):
        for raw, token, expected, same in (("123", 123, "456", True), ("124", 123, "457", False),
                                           (123, 123, 456, True), (True, 1, "not-a-number", False)):
            clean, _, matched = capture.sanitize_registration({"procStart": raw}, token, 456, 0)
            self.assertEqual((clean["procStart"], matched), (expected, same), raw)

    def test_statusline_slots(self):
        for data in ({"context_window_size": SENTINEL, "session_id": SENTINEL, SENTINEL: SENTINEL},
                     SENTINEL, [SENTINEL]):
            entry = capture.sanitize_statusline(data)
            self.assertFalse(leaks(entry), entry)

    def test_manifest_slots(self):
        transcript = {"history_skipped": SENTINEL, "kept_bytes": SENTINEL, "history_filler_bytes": SENTINEL,
                      "records": SENTINEL, "truncated": SENTINEL, SENTINEL: SENTINEL}
        for platform, exe in ((SENTINEL, f"/home/{SENTINEL}/claude"), ("windows", f"C:\\{SENTINEL}\\claude.exe"),
                              ("linux", f"/home/{SENTINEL}/versions/{SENTINEL}")):
            manifest = capture.build_manifest(platform, exe, transcript)
            self.assertFalse(leaks(manifest), manifest)
            self.assertEqual(manifest["name"], capture.DEFAULT_NAME)


class LookAlikes(unittest.TestCase):
    """Values in each slot's own legal alphabet, and near misses of the
    patterns, that must still not pass unchecked."""

    def test_enum_and_identity_slots_reject_slugs_and_digits(self):
        for value in (SLUG, DIGITS):
            record = {"type": value, "subtype": value, "effort": value, "sessionId": value, "agentId": value,
                      "parentAgentId": value,
                      "message": {"id": value, "role": value, "type": value, "stop_reason": value,
                                  "effort": value, "content": [value, {"type": "tool_use", "name": value}]},
                      "compactMetadata": {"trigger": value}}
            out = capture.sanitize_record(record, "real-session", capture.Mapper(), 0)
            self.assertFalse(leaks(out, value), out)
            registration = {"kind": value, "entrypoint": value, "status": value, "version": value,
                            "cwd": value, "pidDomain": f"win32:{value}", "procStart": f"{value}x"}
            clean, domain, _ = capture.sanitize_registration(registration, None, 456, 0)
            self.assertFalse(leaks(clean, value), clean)
            self.assertFalse(leaks(domain, value), domain)
            manifest = capture.build_manifest(value, f"/home/{value}/claude", {})
            self.assertFalse(leaks(manifest, value), manifest)
            entry = capture.sanitize_statusline({"session_id": value, "context_window_size": value})
            self.assertFalse(leaks(entry, value), entry)

    def test_model_and_version_patterns_are_ascii_and_whole_value(self):
        for model in ("claude-opus-5-5\n", "claude-opus-\u0665-\u0665", "claude-opus-5-5-private",
                      "claude-opus-5-5[1m]\n", "xclaude-opus-5-5", "claude-opus-\U0001D7D3"):
            self.assertEqual(capture.model_id(model), capture.UNRECOGNISED_MODEL, repr(model))
        for value in ("1.2.3\n", "\u0661.\u0662.\u0663", "\U0001D7CF.2.3", "1.2.3.4", "v1.2.3"):
            self.assertEqual(capture.version(value), capture.UNRECOGNISED_VERSION, repr(value))
        self.assertEqual(capture.version("2.1.318"), "2.1.318")

    def test_timestamp_slot(self):
        # A superscript digit is a digit to str.isdigit but not to int().
        for value in ("\u00b2", "\uff11\uff12\uff13", "2026-01-01T00:00:00Z\n", SLUG, {}, [], True, math.nan):
            self.assertIsNone(capture.ts_ms(value), repr(value))
        # A naive ISO time counts as UTC, whatever the local time zone.
        self.assertEqual(capture.ts_ms("2026-01-01T00:00:00"), capture.SYNTHETIC_EPOCH_MS)
        self.assertEqual(capture.ts_ms("2026-01-01T00:00:00Z"), capture.SYNTHETIC_EPOCH_MS)
        self.assertEqual(capture.ts_ms(str(capture.SYNTHETIC_EPOCH_MS)), capture.SYNTHETIC_EPOCH_MS)

    def test_registration_shapes(self):
        for raw in ({"value": DIGITS}, [DIGITS], 123.0, "\uff11\uff12\uff13", "123\n", f"{DIGITS}x"):
            clean, _, same = capture.sanitize_registration({"procStart": raw}, 123, 456, 0)
            self.assertEqual((clean["procStart"], same), ("not-a-number", False), repr(raw))
        for raw, expected, domain in (
                (f"win32:{SLUG}", "win32:synthetic-host",
                 {"platform": "win32", "host": "synthetic-host", "namespace": None}),
                ("linux", "linux:synthetic-machine:pid:[1]",
                 {"platform": "linux", "host": "synthetic-machine", "namespace": "pid:[1]"}),
                (f"LINUX:{SLUG}", f"{capture.OTHER}:synthetic-host", None)):
            clean, got, _ = capture.sanitize_registration({"pidDomain": raw}, None, 456, 0)
            self.assertEqual((clean["pidDomain"], got), (expected, domain), raw)
        for raw in (42, None, [SLUG], {"host": SLUG}):
            clean, got, _ = capture.sanitize_registration({"pidDomain": raw}, None, 456, 0)
            self.assertNotIn("pidDomain", clean)
            self.assertIsNone(got)

    def test_registration_times_are_shifted(self):
        registration = {"startedAt": REAL_STARTED_MS, "statusUpdatedAt": str(REAL_UPDATED_MS)}
        shift = REAL_UPDATED_MS - capture.SYNTHETIC_EPOCH_MS
        clean, _, _ = capture.sanitize_registration(registration, None, 456, shift)
        self.assertEqual(clean["startedAt"], capture.SYNTHETIC_EPOCH_MS - 60_000)
        self.assertEqual(clean["statusUpdatedAt"], capture.SYNTHETIC_EPOCH_MS)

    def test_record_shapes(self):
        for record in ({"message": SLUG}, {"message": [SLUG]}, {"compactMetadata": SLUG},
                       {"compactMetadata": [SLUG]}, {"message": {"content": [SLUG, 42, None, [SLUG]]}},
                       {"message": {"content": SLUG}}, {"message": {"usage": SLUG}}):
            out = capture.sanitize_record(record, "real-session", capture.Mapper(), 0)
            self.assertFalse(leaks(out, SLUG), out)
        out = capture.sanitize_record({"message": {"content": [SLUG, {"type": "text", "text": SLUG}]}},
                                      "real-session", capture.Mapper(), 0)
        self.assertEqual(out["message"]["content"], [{"type": "text", "text": ""}])

    def test_executable_paths(self):
        windows = capture.synthetic_executable(
            "windows", f"C:\\Users\\{SLUG}\\.local\\bin\\claude.exe.old.{REAL_STARTED_MS}.31337")
        self.assertEqual(windows, "C:/Users/synthetic/.local/bin/claude.exe.old.1767225600000.4242")
        for exe in (f"C:\\Users\\{SLUG}\\claude.exe", f"C:\\{SLUG}\\claude.exe.old.\uff11.2", None):
            self.assertEqual(capture.synthetic_executable("windows", exe), "C:/Users/synthetic/.local/bin/claude.exe")
        # A version-shaped basename is kept: it is a Claude Code version, not private.
        self.assertEqual(capture.synthetic_executable("linux", f"/home/{SLUG}/.local/share/claude/versions/2.1.318"),
                         "/home/synthetic/.local/share/claude/versions/2.1.318")
        for exe in (f"/home/{SLUG}/versions/2.1.318\n", f"/home/{SLUG}/versions/\u0662.1.318",
                    f"/home/{SLUG}/versions/{SLUG}", f"/home/{SLUG}/{DIGITS}"):
            self.assertEqual(capture.synthetic_executable("linux", exe), "/home/synthetic/.local/bin/claude")


class EndToEnd(unittest.TestCase):
    """Whole captures from a temporary Claude home."""

    def capture(self, transcript_lines: list[str], registration: dict, argv: tuple[str, ...] = (),
                statusline: dict | None = None) -> Path:
        temp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, temp, True)
        root = Path(temp)
        home = root / "claude"
        project = home / "projects" / f"-home-{SENTINEL}-project"
        project.mkdir(parents=True)
        (home / "sessions").mkdir()
        # The registration names this test's own process, so the creation
        # token query reads no other process.
        registration = registration | {"pid": os.getpid(), "sessionId": SESSION}
        (home / "sessions" / f"{os.getpid()}.json").write_text(json.dumps(registration))
        (project / f"{SESSION}.jsonl").write_text("\n".join(transcript_lines) + "\n")
        cache = root / "cache"
        if statusline is not None:
            (cache / "ttam" / "claude-statusline").mkdir(parents=True)
            (cache / "ttam" / "claude-statusline" / f"{SESSION}.json").write_text(json.dumps(statusline))
        out = root / "out"
        with mock.patch.dict(os.environ, {"XDG_CACHE_HOME": str(cache)}), \
                redirect_stdout(io.StringIO()), redirect_stderr(io.StringIO()):
            self.assertEqual(capture.main(["--session", SESSION, "--claude-home", str(home), "--out", str(out),
                                           *argv]), 0)
        return out

    def test_capture_output_holds_no_sentinel(self):
        lines = [json.dumps(sentinel_record()),
                 json.dumps({"type": "assistant", "sessionId": SESSION, "timestamp": "2026-01-01T00:00:00Z",
                             "message": {"id": SENTINEL, "model": "claude-opus-5-5",
                                         "usage": {"input_tokens": 1}, "content": SENTINEL}}),
                 f"{{\"partial\":\"{SENTINEL}",
                 SENTINEL]
        out = self.capture(lines, sentinel_registration(),
                           statusline={"context_window_size": SENTINEL, "model": SENTINEL})
        written = sorted(p for p in out.rglob("*") if p.is_file())
        self.assertEqual({p.name for p in written},
                         {"fixture.json", "4242.json", f"{capture.SYNTHETIC_SESSION}.jsonl", "statusline.json"})
        for path in written:
            self.assertNotIn(SENTINEL.lower().encode(), path.read_bytes().lower(), path)
            self.assertNotIn(SENTINEL.lower(), str(path.relative_to(out)).lower())

    def test_registration_times_without_transcript_times(self):
        # A fresh transcript of records without timestamps: the registration's
        # own times set the anchor, so no absolute time survives.
        out = self.capture([json.dumps({"type": "mode"}), json.dumps({"type": "last-prompt"})],
                           {"startedAt": REAL_STARTED_MS, "statusUpdatedAt": REAL_UPDATED_MS})
        clean = json.loads((out / "claude" / "sessions" / f"{capture.SYNTHETIC_PID}.json").read_text())
        self.assertEqual(clean["startedAt"], capture.SYNTHETIC_EPOCH_MS - 60_000)
        self.assertEqual(clean["statusUpdatedAt"], capture.SYNTHETIC_EPOCH_MS)
        for path in out.rglob("*"):
            if path.is_file():
                data = path.read_bytes()
                for real in (REAL_STARTED_MS, REAL_UPDATED_MS):
                    self.assertNotIn(str(real).encode(), data, path)

    def test_registration_and_transcript_share_one_anchor(self):
        # The registration was updated after the newest record: the interval
        # between them survives, and the newest time becomes the epoch.
        newest_record_ms = REAL_UPDATED_MS - 5_000
        lines = [json.dumps({"type": "user", "sessionId": SESSION, "timestamp": capture.iso(newest_record_ms)})]
        out = self.capture(lines, {"startedAt": REAL_STARTED_MS, "statusUpdatedAt": REAL_UPDATED_MS})
        clean = json.loads((out / "claude" / "sessions" / f"{capture.SYNTHETIC_PID}.json").read_text())
        self.assertEqual(clean["statusUpdatedAt"], capture.SYNTHETIC_EPOCH_MS)
        self.assertEqual(clean["startedAt"], capture.SYNTHETIC_EPOCH_MS - 60_000)
        transcript = out / "claude" / "projects" / "-synthetic-project" / f"{capture.SYNTHETIC_SESSION}.jsonl"
        record = json.loads(transcript.read_text().splitlines()[0])
        self.assertEqual(capture.ts_ms(record["timestamp"]), capture.SYNTHETIC_EPOCH_MS - 5_000)

    def test_name_option_is_gone(self):
        with redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            self.capture([json.dumps({"type": "mode"})], {}, ("--name", SLUG))
        manifest = json.loads((self.capture([json.dumps({"type": "mode"})], {}) / "fixture.json").read_text())
        self.assertEqual(manifest["name"], capture.DEFAULT_NAME)


if __name__ == "__main__":
    unittest.main()
