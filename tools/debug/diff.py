#!/usr/bin/env python3
"""Compare `ttam --json` with the independent probe on this machine.

Lists live sessions that one side sees and the other does not, with the
probe's raw evidence and TTAM's own `explain` decision for that candidate,
and context fields that disagree for sessions both sides see. The two reads
happen a moment apart, so a session that starts or ends in between can show up
as a difference; rerun to confirm. Metadata only; do not commit the output.

Reads the JSON schema of SCHEMA_VERSION (docs/json-schema.md). Rows are matched on their
conversation's session ID and the owning PID; child agent rows (non-null
`child_id`) carry their parent's conversation and are only counted.

Exit status: 0 when every probe-visible Claude session is shown by TTAM or
explained by `ttam explain`, 1 otherwise, 2 when a tool could not run.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

SCHEMA_VERSION = 9


def run_json(command: list[str], timeout: int):
    try:
        done = subprocess.run(command, capture_output=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return None, f"{type(exc).__name__}: {exc}"
    if done.returncode != 0:
        return None, f"exit {done.returncode}: {done.stderr.decode('utf-8', 'replace').strip()[:400]}"
    try:
        return json.loads(done.stdout), None
    except ValueError as exc:
        return None, f"invalid JSON: {exc}"


def explain_for(verdicts: list[dict], provider: str, session: str, pid: int) -> list[dict]:
    hits = []
    for v in verdicts or []:
        if v.get("provider") != provider:
            continue
        same_pid = (v.get("process") or {}).get("pid") == pid
        same_session = v.get("session_id") == session
        if same_pid or same_session:
            hits.append(v)
    return hits


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--ttam", default="ttam", help="ttam executable (default: on PATH)")
    parser.add_argument("--probe", default=str(Path(__file__).with_name("probe.py")), help="probe script")
    parser.add_argument("--ttam-arg", action="append", default=[], help="extra argument for ttam")
    parser.add_argument("--probe-arg", action="append", default=[], help="extra argument for the probe")
    parser.add_argument("--json", action="store_true", help="print the comparison as JSON")
    parser.add_argument("--timeout", type=int, default=90)
    args = parser.parse_args()
    if os.path.exists(args.ttam):
        args.ttam = os.path.abspath(args.ttam)
    else:
        args.ttam = shutil.which(args.ttam) or args.ttam

    probe, error = run_json([sys.executable, args.probe, "--json", *args.probe_arg], args.timeout)
    if probe is None:
        print(f"probe failed: {error}", file=sys.stderr)
        return 2
    snapshot, error = run_json([args.ttam, *args.ttam_arg, "--json"], args.timeout)
    if snapshot is None:
        print(f"ttam --json failed: {error}", file=sys.stderr)
        return 2
    if snapshot.get("schema_version") != SCHEMA_VERSION:
        print(f"ttam --json has schema_version {snapshot.get('schema_version')!r}; "
              f"this script reads {SCHEMA_VERSION}", file=sys.stderr)
        return 2
    explanation, explain_error = run_json([args.ttam, *args.ttam_arg, "--json", "explain"], args.timeout)
    matches = isinstance(explanation, dict) and explanation.get("schema_version") == SCHEMA_VERSION
    verdicts = explanation.get("verdicts") if matches else None
    if explanation is not None and verdicts is None:
        explain_error = f"explain --json is not a schema v{SCHEMA_VERSION} report"

    probe_sessions = {(s["provider"], s["session_id"], s["pid"]): s for s in probe.get("sessions", [])}
    roots, children = {}, []
    for agent in snapshot.get("agents", []):
        key = (agent["provider"], agent["conversation"]["session_id"].lower(), agent["owner"]["pid"])
        if agent.get("child_id") is not None:
            children.append(agent)
        else:
            roots[key] = agent

    report = {"missing_in_ttam": [], "extra_in_ttam": [], "context_differences": [],
              "children_in_ttam": len(children), "explain_available": verdicts is not None,
              "explain_error": explain_error}
    for key, session in sorted(probe_sessions.items()):
        if key in roots:
            continue
        decisions = explain_for(verdicts, key[0], key[1], key[2])
        report["missing_in_ttam"].append({
            "provider": key[0], "session_id": key[1], "pid": key[2],
            "probe_evidence": session.get("evidence"),
            "ttam_explain": [{"status": d.get("status"), "subject": d.get("subject"),
                                 "reason": d.get("reason")} for d in decisions],
            "explained": bool(decisions),
        })
    for key, agent in sorted(roots.items()):
        if key not in probe_sessions:
            report["extra_in_ttam"].append({
                "provider": key[0], "session_id": key[1], "pid": key[2], "evidence": agent.get("evidence"),
                "shared_with": agent.get("shared_with")})
            continue
        expected = probe_sessions[key].get("context") or {}
        if not expected or agent.get("shared_with"):
            continue
        usage = agent.get("usage") or {}
        problems = []
        if expected.get("capacity") and not usage.get("context_capacity"):
            problems.append("TTAM capacity unknown although the probe knows it")
        if expected.get("tokens") is not None and usage.get("context_tokens") is None:
            problems.append("TTAM context unknown although the probe found it")
        elif expected.get("tokens") is not None and usage.get("context_tokens") != expected["tokens"]:
            problems.append("context tokens differ (a call may have landed between the reads)")
        if expected.get("unknown_reason") and usage.get("context_tokens") is not None:
            problems.append("TTAM shows context although the probe found none current")
        if problems:
            report["context_differences"].append({
                "provider": key[0], "session_id": key[1], "pid": key[2], "problems": problems,
                "probe": {k: expected.get(k) for k in ("tokens", "tokens_source", "capacity", "capacity_source",
                                                       "unknown_reason") if k in expected},
                "ttam": {k: usage.get(k) for k in ("context_tokens", "context_source", "context_capacity",
                                                       "context_capacity_source", "output_since_start")},
                "ttam_model": agent.get("model")})

    unexplained = [m for m in report["missing_in_ttam"] if m["provider"] == "claude" and not m["explained"]]
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(f"probe sessions: {len(probe_sessions)} | TTAM roots: {len(roots)} | TTAM children: {len(children)}")
        if explain_error:
            print(f"ttam explain unavailable: {explain_error}")
        for title, items in (("Seen by the probe, not shown by TTAM", report["missing_in_ttam"]),
                             ("Shown by TTAM, not seen by the probe", report["extra_in_ttam"]),
                             ("Context differences", report["context_differences"])):
            print(f"\n{title}: {len(items)}")
            for item in items:
                print(f"  {item['provider']} {item['session_id']} pid {item['pid']}")
                for field in ("probe_evidence", "evidence", "problems", "probe", "ttam", "ttam_model"):
                    if field in item:
                        print(f"      {field}: {item[field]}")
                for decision in item.get("ttam_explain", []):
                    print(f"      explain: {decision['status']} {decision['subject']}: {decision['reason']}")
                if "explained" in item and not item["explained"]:
                    print("      explain: no TTAM decision for this candidate (unexplained)")
        print(f"\nUnexplained missing Claude sessions: {len(unexplained)}")
    return 1 if unexplained else 0


if __name__ == "__main__":
    sys.exit(main())
