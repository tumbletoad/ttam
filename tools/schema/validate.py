#!/usr/bin/env python3
# /// script
# requires-python = ">=3.10"
# dependencies = ["jsonschema>=4.23,<5"]
# ///
"""Validate TTAM JSON output against schemas/*-v9.schema.json.

Uses the reference `jsonschema` implementation (Draft 2020-12). Each document
is checked twice: against the published schemas, which tolerate fields and
enum values added later, and in strict mode, which closes them, so a field or
value that the schema does not document is caught. It also checks that every
integer is within JavaScript's safe range and the row identity rules of
docs/json-schema.md.

The recorded conversations (*.jsonl) are checked record by record: each line
TTAM writes against the lines schema, with the same checks of the snapshot it
carries, and each record against the forms the reference lists.

Inputs: the committed samples in tests/fixtures/json/ unless files are given,
`--ttam BIN` adds `BIN --demo --json` and `BIN --demo --json usage`, and
`--live` adds `BIN --json`, `BIN --json explain` and `BIN --json usage
--cached` on this machine. Only counts and JSON paths are printed, never
values, so live output stays private. `--self-test` checks that broken
documents are rejected.

Exit status: 0 when everything validates, 1 when something does not, 2 when
a command could not run.
"""

from __future__ import annotations

import argparse
import copy
import json
import random
import shutil
import subprocess
import sys
from pathlib import Path

from jsonschema import Draft202012Validator
from referencing import Registry, Resource

ROOT = Path(__file__).resolve().parents[2]
SCHEMAS = ROOT / "schemas"
SAMPLES = ROOT / "tests" / "fixtures" / "json"
MAX_SAFE = 2**53 - 1
KNOWN_KINDS = {"session", "subagent", "workflow_agent"}
# The provider of the invented session in the recorded conversation with usage
# on, which no provider is (docs/json-schema.md, "Recorded conversations").
UNKNOWN_PROVIDER = "example"


def load_schemas() -> dict[str, dict]:
    schemas = {}
    for name in ("snapshot", "explain", "usage", "lines"):
        schema = json.loads((SCHEMAS / f"{name}-v9.schema.json").read_text(encoding="utf-8"))
        Draft202012Validator.check_schema(schema)
        schemas[name] = schema
    return schemas


def strict(schema):
    """Close the open ends: no undocumented fields, only known enum values."""
    if isinstance(schema, list):
        return [strict(item) for item in schema]
    if not isinstance(schema, dict):
        return schema
    out = {key: strict(value) for key, value in schema.items()}
    branches = out.get("anyOf")
    if (isinstance(branches, list) and len(branches) == 2 and "enum" in branches[0]
            and branches[1] == {"type": "string"}):
        del out["anyOf"]
        out["enum"] = branches[0]["enum"]
    if "properties" in out:
        out.setdefault("additionalProperties", False)
    return out


def validators(schemas: dict[str, dict], closed: bool) -> dict[str, Draft202012Validator]:
    docs = {name: strict(copy.deepcopy(s)) if closed else s for name, s in schemas.items()}
    registry = Registry().with_resources(
        (doc["$id"], Resource.from_contents(doc)) for doc in docs.values())
    return {name: Draft202012Validator(doc, registry=registry) for name, doc in docs.items()}


def unsafe_integers(value, path="$"):
    if isinstance(value, bool):
        return []
    if isinstance(value, int):
        return [] if abs(value) <= MAX_SAFE else [path]
    if isinstance(value, list):
        return [p for i, item in enumerate(value) for p in unsafe_integers(item, f"{path}[{i}]")]
    if isinstance(value, dict):
        return [p for key, item in value.items() for p in unsafe_integers(item, f"{path}.{key}")]
    return []


def identity_problems(doc: dict) -> list[str]:
    """The row identity rules; see docs/json-schema.md."""
    problems = []
    home_ids = [h.get("id") for h in doc.get("homes", [])]
    if len(set(home_ids)) != len(home_ids):
        problems.append("duplicate home IDs")
    homes = set(home_ids)
    if "verdicts" in doc:
        for i, verdict in enumerate(doc["verdicts"]):
            if verdict.get("home_id") is not None and verdict["home_id"] not in homes:
                problems.append(f"$.verdicts[{i}].home_id is not a listed home")
        return problems
    rows = {}
    for i, row in enumerate(doc.get("agents", [])):
        if row.get("row_id") in rows:
            problems.append(f"$.agents[{i}].row_id is not unique")
        rows[row.get("row_id")] = row
    for i, row in enumerate(doc.get("agents", [])):
        at = f"$.agents[{i}]"
        conversation = row.get("conversation") or {}
        if row.get("provider") != conversation.get("provider"):
            problems.append(f"{at}.provider differs from its conversation")
        if row.get("home_id") != conversation.get("home_id"):
            problems.append(f"{at}.home_id differs from its conversation")
        if row.get("home_id") not in homes:
            problems.append(f"{at}.home_id is not a listed home")
        if row.get("kind") in KNOWN_KINDS and (row.get("kind") == "session") != (row.get("child_id") is None):
            problems.append(f"{at}: kind and child_id disagree")
        parent = rows.get(row.get("parent_row_id")) if row.get("parent_row_id") is not None else None
        if row.get("parent_row_id") is not None and parent is None:
            problems.append(f"{at}.parent_row_id is not a row in this snapshot")
        # A child whose parent is no longer observed has a null parent_row_id.
        if row.get("child_id") is not None and parent is not None and (
                parent.get("conversation") != conversation or parent.get("owner") != row.get("owner")):
            problems.append(f"{at}: child row outside its parent's conversation or process")
    for i, event in enumerate(doc.get("events", [])):
        row = rows.get(event["row_id"])
        if row and any(event[key] != row[key] for key in ("provider", "home_id")):
            problems.append(f"$.events[{i}] disagrees with its row")
        for field, kind in (("waiting_for", "waiting"), ("failure", "failed")):
            if event[field] is not None and event["kind"] != kind:
                problems.append(f"$.events[{i}].{field} on a different kind of event")
    for i, usage in enumerate(doc.get("account_usage", [])):
        if usage.get("home_id") not in homes:
            problems.append(f"$.account_usage[{i}].home_id is not a listed home")
    return problems


def document_kind(doc) -> str:
    if isinstance(doc, dict) and "verdicts" in doc:
        return "explain"
    if isinstance(doc, dict) and "account_usage" in doc and "agents" not in doc:
        return "usage"
    return "snapshot"


def check(doc, open_validators, strict_validators) -> tuple[str, list[str]]:
    kind = document_kind(doc)
    problems = []
    for mode, chosen in (("schema", open_validators), ("strict", strict_validators)):
        for error in sorted(chosen[kind].iter_errors(doc), key=lambda e: list(e.absolute_path)):
            problems.append(f"{mode}: {error.json_path} fails {error.validator}")
    problems += [f"unsafe integer at {path}" for path in unsafe_integers(doc)]
    if not problems:
        problems += identity_problems(doc)
    return kind, problems


def as_known(value):
    """`value` with UNKNOWN_PROVIDER named as a provider ttam knows: strict mode
    closes the provider, which the published schema keeps open."""
    if isinstance(value, list):
        return [as_known(item) for item in value]
    if isinstance(value, dict):
        return {key: "claude" if key == "provider" and item == UNKNOWN_PROVIDER else as_known(item)
                for key, item in value.items()}
    return value


def line_types(open_validators) -> set[str]:
    """The line types the lines schema names."""
    schema = open_validators["lines"].schema
    defs = schema["$defs"]
    return {defs[branch["$ref"].rsplit("/", 1)[1]]["properties"]["type"]["const"] for branch in schema["anyOf"]}


def check_line(line, open_validators, strict_validators) -> list[str]:
    """One line TTAM writes, as the document checks do. A consumer skips a
    line whose type it does not know; TTAM's own lines have known types."""
    problems = []
    if isinstance(line, dict) and isinstance(line.get("type"), str) and line["type"] not in line_types(open_validators):
        return [f"strict: a line of the undocumented type {line['type']!r}"]
    for mode, chosen, doc in (("schema", open_validators, line),
                              ("strict", strict_validators, as_known(line))):
        for error in sorted(chosen["lines"].iter_errors(doc), key=lambda e: list(e.absolute_path)):
            problems.append(f"{mode}: {error.json_path} fails {error.validator}")
    problems += [f"unsafe integer at {path}" for path in unsafe_integers(line)]
    if not problems and isinstance(line, dict) and line.get("type") == "snapshot":
        problems += identity_problems(line["snapshot"])
    return problems


def check_conversation(text: str, open_validators, strict_validators) -> tuple[int, list[str]]:
    """A recorded conversation: the number of lines ttam writes in it, and
    what is wrong, record by record."""
    problems = []
    written = []
    records = text.splitlines()
    for number, raw in enumerate(records, 1):
        at = f"record {number}"
        try:
            record = json.loads(raw)
        except ValueError:
            problems.append(f"{at} is not JSON")
            continue
        keys = set(record) if isinstance(record, dict) else set()
        sender = record.get("from") if isinstance(record, dict) else None
        if sender == "ttam" and keys == {"from", "line"} and isinstance(record["line"], str):
            try:
                line = json.loads(record["line"])
            except ValueError:
                problems.append(f"{at}: the line is not JSON")
                continue
            written.append(line)
            problems += [f"{at}: {problem}" for problem in check_line(line, open_validators, strict_validators)]
        elif sender == "ttam" and keys == {"from", "exit"} and type(record["exit"]) is int:
            if number != len(records):
                problems.append(f"{at}: lines follow the exit")
        elif sender == "consumer" and keys == {"from", "line"} and isinstance(record["line"], str):
            pass
        elif record != {"from": "consumer", "close": "input"}:
            problems.append(f"{at} is no record the reference lists")
    if not written or not isinstance(written[0], dict) or written[0].get("type") != "hello":
        problems.append("the first line ttam writes is no hello")
    if not records or '"exit"' not in records[-1]:
        problems.append("the conversation does not end with the exit")
    return len(written), problems


def summary(kind: str, doc: dict) -> str:
    if kind == "explain":
        return f"{len(doc.get('verdicts', []))} verdicts, {len(doc.get('homes', []))} homes"
    if kind == "usage":
        return f"{len(doc.get('account_usage', []))} accounts, {len(doc.get('homes', []))} homes"
    return f"{len(doc.get('agents', []))} rows, {len(doc.get('homes', []))} homes"


def run_json(command: list[str]):
    try:
        done = subprocess.run(command, capture_output=True, timeout=120, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, f"{type(exc).__name__}"
    # `usage` exits with 3, and still prints its report, when an account has no reading.
    if done.returncode != 0 and not ("usage" in command and done.returncode == 3):
        return None, f"exit {done.returncode}"
    try:
        return json.loads(done.stdout), None
    except ValueError:
        return None, "invalid JSON"


def decimal_boundaries(open_validators) -> list[str]:
    """The decimal string pattern accepts exactly 0..2^64-1 without leading zeros."""
    snapshot = open_validators["snapshot"]
    decimal = snapshot.evolve(schema={"$ref": snapshot.schema["$id"] + "#/$defs/DecimalU64"})
    maximum = str(2**64 - 1)
    cases = ["0", "1", "9007199254740993", "10000000000000000000", maximum, str(2**64),
             "18446744073709551620", "99999999999999999999", "1" + "0" * 20, "", "00", "01",
             "1\n", "\n1", maximum + "\n", " 1", "+1", "-1", "1.0", "\uff11"]
    for i, digit in enumerate(maximum):
        rest, d = len(maximum) - i - 1, int(digit)
        if d < 9:
            cases.append(maximum[:i] + str(d + 1) + "0" * rest)
        if d > 0 and not (i == 0 and d == 1):
            cases.append(maximum[:i] + str(d - 1) + "9" * rest)
    rng = random.Random(2)
    for _ in range(2000):
        cases += [str(rng.randrange(2**64)), str(rng.randrange(2**64, 10**20))]

    def canonical(text):
        return (text.isascii() and text.isdigit() and len(text) <= 20
                and (text == "0" or not text.startswith("0")) and int(text) < 2**64)

    wrong = [c for c in cases if decimal.is_valid(c) != canonical(c)]
    return [f"decimal pattern disagrees with the u64 domain for {c!r}" for c in wrong[:5]]


def self_test(open_validators, strict_validators) -> list[str]:
    base = json.loads((SAMPLES / "snapshot-synthetic-windows.json").read_text(encoding="utf-8"))
    failures = []
    if check(base, open_validators, strict_validators)[1]:
        failures.append("the Windows sample does not validate")

    def mutated(edit):
        doc = copy.deepcopy(base)
        edit(doc)
        return doc

    rejected = {
        "numeric creation token": lambda d: d["agents"][0]["owner"].update(started=int(d["agents"][0]["owner"]["started"])),
        "integer beyond 2^53-1": lambda d: d["agents"][0]["usage"].update(input_tokens=2**53),
        "missing field": lambda d: d["agents"][0].pop("conversation"),
        "wrong schema version": lambda d: d.update(schema_version=8),
        "missing event home": lambda d: d["events"][0].pop("home_id"),
        "null event row": lambda d: d["events"][0].update(row_id=None),
        "reason on a start": lambda d: d["events"][0].update(kind="started", waiting_for="question"),
        "too many events": lambda d: d.update(events=d["events"][:1] * 31),
        "non-canonical decimal": lambda d: d["agents"][0]["owner"].update(started="0123"),
        "dangling parent row": lambda d: d["agents"][1].update(parent_row_id="missing"),
        "child outside its conversation": lambda d: d["agents"][1]["conversation"].update(session_id="other"),
    }
    for name, edit in rejected.items():
        if not check(mutated(edit), open_validators, strict_validators)[1]:
            failures.append(f"accepted a document with a {name}")
    failures += decimal_boundaries(open_validators)
    # Forward compatibility: the published schema accepts additions, strict mode flags them.
    for name, edit in {
        "new field": lambda d: d["agents"][0].update(future_field=True),
        "new event kind": lambda d: d["events"][0].update(kind="resumed"),
        "new enum value": lambda d: d["agents"][0].update(kind="team_member"),
    }.items():
        doc = mutated(edit)
        if list(open_validators["snapshot"].iter_errors(doc)):
            failures.append(f"the published schema rejects a {name}")
        if not list(strict_validators["snapshot"].iter_errors(doc)):
            failures.append(f"strict mode accepts an undocumented {name}")
    conversation = (SAMPLES / "query-usage-on.jsonl").read_text(encoding="utf-8")
    if check_conversation(conversation, open_validators, strict_validators)[1]:
        failures.append("the conversation with usage on does not validate")
    for name, old, new in (
        ("hello of another query version", '\\"query_version\\":2', '\\"query_version\\":3'),
        ("snapshot line without settling", '\\"settling\\":true,', ""),
        ("exit without a code", '{"from":"ttam","exit":0}', '{"from":"ttam","exit":"0"}'),
        ("line of an undocumented type", '\\"type\\":\\"snapshot\\"', '\\"type\\":\\"later\\"'),
    ):
        if old not in conversation:
            failures.append(f"the conversation has nothing to break into a {name}")
        elif not check_conversation(conversation.replace(old, new, 1), open_validators, strict_validators)[1]:
            failures.append(f"accepted a conversation with a {name}")
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("files", nargs="*", type=Path, help="JSON documents (default: the committed samples)")
    parser.add_argument("--ttam", help="ttam executable for --demo --json and --live")
    parser.add_argument("--live", action="store_true", help="also validate this machine's --json, explain --json and usage --json --cached")
    parser.add_argument("--self-test", action="store_true", help="check that broken documents are rejected")
    args = parser.parse_args()
    if args.live and not args.ttam:
        parser.error("--live needs --ttam")
    if args.ttam:
        resolved = Path(args.ttam)
        args.ttam = str(resolved.resolve()) if resolved.exists() else shutil.which(args.ttam) or args.ttam

    schemas = load_schemas()
    open_validators = validators(schemas, closed=False)
    strict_validators = validators(schemas, closed=True)
    documents = []
    conversations = []
    for path in args.files or sorted([*SAMPLES.glob("*.json"), *SAMPLES.glob("*.jsonl")]):
        text = Path(path).read_text(encoding="utf-8")
        if Path(path).suffix == ".jsonl":
            conversations.append((str(path), text))
        else:
            documents.append((str(path), json.loads(text), None))
    if args.ttam:
        commands = [("--demo --json", [args.ttam, "--demo", "--json"]),
                    ("--demo --json usage", [args.ttam, "--demo", "--json", "usage"])]
        if args.live:
            commands += [("--json", [args.ttam, "--json"]),
                         ("--json explain", [args.ttam, "--json", "explain"]),
                         ("--json usage --cached", [args.ttam, "--json", "usage", "--cached"])]
        for label, command in commands:
            doc, error = run_json(command)
            documents.append((f"ttam {label}", doc, error))

    status = 0
    for name, doc, error in documents:
        if error:
            print(f"ERROR {name}: {error}")
            status = max(status, 2)
            continue
        kind, problems = check(doc, open_validators, strict_validators)
        if problems:
            status = max(status, 1)
            print(f"FAIL  {kind:<8} {name}")
            for problem in problems[:20]:
                print(f"        {problem}")
        else:
            print(f"ok    {kind:<8} {name} ({summary(kind, doc)})")
    for name, text in conversations:
        count, problems = check_conversation(text, open_validators, strict_validators)
        if problems:
            status = max(status, 1)
            print(f"FAIL  lines    {name}")
            for problem in problems[:20]:
                print(f"        {problem}")
        else:
            print(f"ok    lines    {name} ({count} lines ttam writes)")
    if args.self_test:
        failures = self_test(open_validators, strict_validators)
        for failure in failures:
            print(f"FAIL  self-test: {failure}")
        if failures:
            status = max(status, 1)
        else:
            print("ok    self-test: broken documents are rejected, additions are tolerated")
    return status


if __name__ == "__main__":
    sys.exit(main())
