#!/usr/bin/env python3
"""Write a local diagnostic capture of a Claude detection case.

A capture is diagnostic material for a local folder, not a test fixture. It
keeps only an allowlisted structure, and every value it keeps is constrained:
record types, subtypes, efforts, roles, stop reasons, statuses, entrypoints
and platforms come from fixed lists (anything else becomes a placeholder),
model IDs and versions must match strict patterns, counts must be integers,
and timestamps become relative times on a synthetic epoch. Session, message
and agent IDs, PIDs, process tokens, paths, host names, titles, tool names and
all message content are replaced by synthetic values. Record sizes and
intervals are kept, so the case still reproduces. A committed fixture is
rebuilt by hand from invented values, in the same layout. Never commit a
capture.

Layout written under --out:
  fixture.json                               manifest in the layout the Rust tests load
  claude/sessions/4242.json                  sanitized registration (if any)
  claude/projects/-synthetic-project/<id>.jsonl  sanitized transcript window
  statusline.json                            sanitized statusline entry (if any)
"""

from __future__ import annotations

import argparse
import glob
import json
import math
import os
import re
import sys
from pathlib import Path

# Patterns are ASCII-only and used with fullmatch, so neither a trailing
# newline nor a non-ASCII digit passes.
UUID = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}", re.ASCII)
SYNTHETIC_SESSION = "11111111-2222-4333-8444-555555555555"
SYNTHETIC_PID = 4242
SYNTHETIC_EPOCH_MS = 1_767_225_600_000  # 2026-01-01T00:00:00Z: newest kept timestamp
SYNTHETIC_TICKS = 123_456
SYNTHETIC_FILETIME = 134_000_000_000_000_000
USAGE_KEYS = ("input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
HISTORY_FILLER_LINE = 16 * 1024
# Timestamps outside 2000-01-01 .. 2100-01-01 are dropped.
MIN_MS, MAX_MS = 946_684_800_000, 4_102_444_800_000

# Enumerated values. Any other string becomes OTHER.
OTHER = "other"
RECORD_TYPES = frozenset({
    "user", "assistant", "system", "attachment", "summary", "progress", "result", "api-request",
    "queue-operation", "last-prompt", "mode", "session-owner", "atis-latch", "custom-title", "tag",
    "file-history-snapshot",
})
SUBTYPES = frozenset({"compact_boundary", "api_error", "informational", "local_command", "turn_duration"})
EFFORTS = frozenset({"minimal", "low", "medium", "high", "xhigh", "max"})
ROLES = frozenset({"user", "assistant"})
MESSAGE_TYPES = frozenset({"message"})
STOP_REASONS = frozenset({"end_turn", "tool_use", "max_tokens", "stop_sequence", "pause_turn", "refusal",
                          "model_context_window_exceeded"})
TRIGGERS = frozenset({"manual", "auto"})
STATUSES = frozenset({"busy", "working", "running", "idle", "ready", "waiting", "waiting_for_input",
                      "needs_input", "shell"})
KINDS = frozenset({"interactive", "print", "sdk"})
ENTRYPOINTS = frozenset({"cli", "sdk-cli", "sdk-ts", "sdk-py", "claude-vscode", "claude-desktop", "mcp",
                         "github-action", "remote"})
PLATFORMS = frozenset({"linux", "windows"})
# Registration pidDomain prefixes that TTAM understands.
DOMAIN_PREFIXES = frozenset({"linux", "win32"})
# claude-<family>-<n>[-<n>][-<date>][[1m]], or the older claude-<n>[-<n>]-<family>[-<date>].
FAMILY = r"(?:opus|sonnet|haiku|fable)"
MODEL = re.compile(rf"claude-(?:{FAMILY}-\d{{1,2}}(?:-\d{{1,2}})?|\d{{1,2}}(?:-\d{{1,2}})?-{FAMILY})"
                   r"(?:-\d{8})?(?:\[1m\])?", re.ASCII)
SYNTHETIC_MODEL = "<synthetic>"  # Claude Code's API-error placeholder
UNRECOGNISED_MODEL = "claude-unrecognised"
VERSION = re.compile(r"\d{1,3}\.\d{1,3}\.\d{1,4}", re.ASCII)
UNRECOGNISED_VERSION = "0.0.0"
# The manifest name is fixed: the fixture author names a committed fixture by hand.
DEFAULT_NAME = "captured-case"
DESCRIPTION = ("Local diagnostic capture: allowlisted structure, sizes, intervals and counts of one session. "
               "Not a fixture: rebuild a committed fixture by hand from invented values.")


def enum(value, allowed: frozenset) -> str | None:
    """A known string as is, any other string as OTHER, anything else None."""
    if not isinstance(value, str):
        return None
    return value if value in allowed else OTHER


def count(value) -> int | None:
    """A non-negative integer below 2^53. Never a bool, float or string."""
    if isinstance(value, int) and not isinstance(value, bool) and 0 <= value < 2**53:
        return value
    return None


def model_id(value) -> str | None:
    if not isinstance(value, str):
        return None
    if value == SYNTHETIC_MODEL or (len(value) <= 64 and MODEL.fullmatch(value)):
        return value
    return UNRECOGNISED_MODEL


def version(value) -> str | None:
    if not isinstance(value, str):
        return None
    return value if VERSION.fullmatch(value) else UNRECOGNISED_VERSION


def ts_ms(value):
    """Epoch milliseconds, or None. A naive ISO time counts as UTC, so the
    operator's time zone never shifts an interval."""
    if isinstance(value, bool):
        return None
    if isinstance(value, float) and not math.isfinite(value):
        return None
    if isinstance(value, (int, float)):
        ms = int(value if value > 1e11 else value * 1000)
        return ms if MIN_MS <= ms <= MAX_MS else None
    if isinstance(value, str) and len(value) <= 40:
        if value.isascii() and value.isdigit():
            return ts_ms(int(value))
        from datetime import datetime, timezone
        try:
            parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
            if parsed.tzinfo is None:
                parsed = parsed.replace(tzinfo=timezone.utc)
            return ts_ms(parsed.timestamp())
        except (ValueError, OverflowError, OSError):
            return None
    return None


def iso(ms: int) -> str:
    from datetime import datetime, timezone
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).isoformat(timespec="milliseconds").replace("+00:00", "Z")


class Mapper:
    """Stable synthetic replacements for identifiers."""

    def __init__(self):
        self.ids: dict[tuple[str, str], str] = {}

    def get(self, kind: str, value: str) -> str:
        key = (kind, value)
        if key not in self.ids:
            n = sum(1 for k in self.ids if k[0] == kind) + 1
            self.ids[key] = {"msg": f"msg_synthetic_{n:04d}", "agent": f"synthetic{n:04d}",
                             "uuid": f"00000000-0000-4000-8000-{n:012d}"}[kind]
        return self.ids[key]


def sanitize_record(rec: dict, real_session: str, mapper: Mapper, shift: int) -> dict:
    out: dict = {}
    for key, allowed in (("type", RECORD_TYPES), ("subtype", SUBTYPES)):
        value = enum(rec.get(key), allowed)
        if value is not None:
            out[key] = value
    for key in ("isApiErrorMessage", "isSidechain", "isMeta"):
        if isinstance(rec.get(key), bool):
            out[key] = rec[key]
    if isinstance(rec.get("sessionId"), str):
        out["sessionId"] = SYNTHETIC_SESSION if rec["sessionId"] == real_session else mapper.get("uuid", rec["sessionId"])
    for key in ("agentId", "parentAgentId"):
        if isinstance(rec.get(key), str):
            out[key] = mapper.get("agent", rec[key])
    effort = enum(rec.get("effort"), EFFORTS)
    if effort is not None:
        out["effort"] = effort
    stamp = ts_ms(rec.get("timestamp"))
    if stamp is not None:
        out["timestamp"] = iso(stamp - shift)
    msg = rec.get("message")
    if isinstance(msg, dict):
        clean: dict = {}
        if isinstance(msg.get("id"), str):
            clean["id"] = mapper.get("msg", msg["id"])
        for key, value in (("model", model_id(msg.get("model"))),
                           ("role", enum(msg.get("role"), ROLES)),
                           ("type", enum(msg.get("type"), MESSAGE_TYPES)),
                           ("stop_reason", enum(msg.get("stop_reason"), STOP_REASONS)),
                           ("effort", enum(msg.get("effort"), EFFORTS))):
            if value is not None:
                clean[key] = value
        usage = msg.get("usage")
        if isinstance(usage, dict):
            clean["usage"] = {k: usage[k] for k in USAGE_KEYS if count(usage.get(k)) is not None}
        content = msg.get("content")
        if isinstance(content, list):
            # Tool names can reveal integrations: keep only the block shape.
            clean["content"] = [{"type": "tool_use", "name": "synthetic_tool"} if b.get("type") == "tool_use"
                                else {"type": "text", "text": ""}
                                for b in content if isinstance(b, dict)][:16]
        elif content is not None:
            clean["content"] = ""
        out["message"] = clean
    cm = rec.get("compactMetadata")
    if isinstance(cm, dict):
        meta: dict = {}
        trigger = enum(cm.get("trigger"), TRIGGERS)
        if trigger is not None:
            meta["trigger"] = trigger
        for key in ("preTokens", "postTokens"):
            if count(cm.get(key)) is not None:
                meta[key] = cm[key]
        out["compactMetadata"] = meta
    return out


def sanitize_registration(registration: dict, token, synthetic_token: int, shift: int) -> tuple[dict, dict | None, bool]:
    """(registration, manifest pid_domain, whether procStart matched the live token).

    Of procStart only the identity relation survives: whether it equalled the
    live process's creation token, and whether it was a decimal string, a
    number or something else.
    """
    clean: dict = {"pid": SYNTHETIC_PID, "sessionId": SYNTHETIC_SESSION, "cwd": "/synthetic/project"}
    raw = registration.get("procStart")
    same = False
    if isinstance(raw, str) and re.fullmatch(r"\d{1,20}", raw, re.ASCII):
        same = token is not None and int(raw) == token
        clean["procStart"] = str(synthetic_token if same else synthetic_token + 1)
    elif isinstance(raw, int) and not isinstance(raw, bool):
        same = token is not None and raw == token
        clean["procStart"] = synthetic_token if same else synthetic_token + 1
    elif raw is not None:
        clean["procStart"] = "not-a-number"
    domain, pid_domain = registration.get("pidDomain"), None
    if isinstance(domain, str):
        prefix = domain.split(":", 1)[0]
        if prefix == "linux":
            clean["pidDomain"] = "linux:synthetic-machine:pid:[1]"
            pid_domain = {"platform": "linux", "host": "synthetic-machine", "namespace": "pid:[1]"}
        elif prefix in DOMAIN_PREFIXES:
            clean["pidDomain"] = f"{prefix}:synthetic-host"
            pid_domain = {"platform": prefix, "host": "synthetic-host", "namespace": None}
        else:
            clean["pidDomain"] = f"{OTHER}:synthetic-host"
    for key, value in (("kind", enum(registration.get("kind"), KINDS)),
                       ("entrypoint", enum(registration.get("entrypoint"), ENTRYPOINTS)),
                       ("status", enum(registration.get("status"), STATUSES)),
                       ("version", version(registration.get("version")))):
        if value is not None:
            clean[key] = value
    for key in ("startedAt", "statusUpdatedAt"):
        stamp = ts_ms(registration.get(key))
        if stamp is not None:
            clean[key] = stamp - shift
    return clean, pid_domain, same


def sanitize_statusline(data) -> dict:
    size = count(data.get("context_window_size")) if isinstance(data, dict) else None
    return {"session_id": SYNTHETIC_SESSION, "written_at": SYNTHETIC_EPOCH_MS, "context_window_size": size}


def synthetic_token_for(platform) -> int:
    return SYNTHETIC_FILETIME if platform == "windows" else SYNTHETIC_TICKS


def build_manifest(platform, exe, transcript: dict) -> dict:
    """The capture's manifest. Its name and description are fixed, so no free
    text reaches the output."""
    platform = platform if platform in PLATFORMS else OTHER
    stats = {}
    for key in ("history_skipped", "truncated"):
        stats[key] = transcript.get(key) is True
    for key in ("kept_bytes", "history_filler_bytes", "records"):
        stats[key] = count(transcript.get(key))
    return {
        "schema": 1,
        "name": DEFAULT_NAME,
        "description": DESCRIPTION,
        "platform": platform,
        "process": {
            "pid": SYNTHETIC_PID, "started": synthetic_token_for(platform),
            "started_at_ms": SYNTHETIC_EPOCH_MS - 86_400_000,
            "executable": synthetic_executable(platform, exe),
            "args": [],
        },
        "registration_file": None, "transcript_file": f"claude/projects/-synthetic-project/{SYNTHETIC_SESSION}.jsonl",
        "statusline_file": None, "pid_domain": None,
        "transcript": stats,
    }


def padded(record: dict, length: int) -> bytes:
    line = json.dumps(record, separators=(",", ":")).encode()
    if len(line) < length:
        # Preserve the original record size so bounded-window behaviour matches.
        record = dict(record, _pad="")
        base = len(json.dumps(record, separators=(",", ":")).encode())
        record["_pad"] = "x" * max(0, length - base)
        line = json.dumps(record, separators=(",", ":")).encode()
    return line


def find_cut(path: str, size: int, window: int, search: int) -> int:
    """Start of the kept range: the newest assistant usage or compact boundary
    before the tail window, whichever is earlier, bounded by --search."""
    floor = max(0, size - search)
    with open(path, "rb") as fh:
        fh.seek(floor)
        data = fh.read(size - floor)
    cut = max(0, size - window)
    lines = data.split(b"\n")
    offset = floor
    starts = []
    for line in lines:
        starts.append((offset, line))
        offset += len(line) + 1
    if floor > 0:
        starts = starts[1:]
    need_usage = need_boundary = True
    for start, line in reversed(starts):
        if not (need_usage or need_boundary):
            break
        if need_usage and b'"assistant"' in line and b'"usage"' in line:
            try:
                rec = json.loads(line)
            except ValueError:
                continue
            msg = rec.get("message") if isinstance(rec, dict) else None
            if rec.get("type") == "assistant" and isinstance(msg, dict) and isinstance(msg.get("usage"), dict) \
                    and rec.get("isApiErrorMessage") is not True and not str(msg.get("model", "")).startswith("<"):
                cut = min(cut, start)
                need_usage = False
        elif need_boundary and b"compact_boundary" in line:
            cut = min(cut, start)
            need_boundary = False
    # Align to a record start.
    for start, _ in starts:
        if start >= cut:
            return start
    return cut


def process_token(pid: int):
    """(token, platform, kind) for a live PID, without reading command lines."""
    if sys.platform.startswith("linux"):
        try:
            stat = open(f"/proc/{pid}/stat").read()
            ticks = int(stat[stat.rindex(")") + 2:].split()[19])
            exe = os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
        except (OSError, ValueError, IndexError):
            return None, "linux", None
        return ticks, "linux", exe
    if sys.platform == "win32":
        import ctypes
        import ctypes.wintypes as wt
        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.OpenProcess.restype = wt.HANDLE
        k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
        handle = k32.OpenProcess(0x1000, False, pid)
        if not handle:
            return None, "windows", None
        try:
            times = [wt.FILETIME() for _ in range(4)]
            ok = k32.GetProcessTimes(wt.HANDLE(handle), *[ctypes.byref(t) for t in times])
            size = wt.DWORD(32768)
            buf = ctypes.create_unicode_buffer(size.value)
            exe = buf.value if k32.QueryFullProcessImageNameW(wt.HANDLE(handle), 0, buf, ctypes.byref(size)) else None
        finally:
            k32.CloseHandle(wt.HANDLE(handle))
        token = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime if ok else None
        return token, "windows", exe
    return None, sys.platform, None


def synthetic_executable(platform: str, exe: str | None) -> str:
    base = re.split(r"[\\/]", exe if isinstance(exe, str) else "")[-1]
    if platform == "windows":
        if re.fullmatch(r"claude\.exe\.old\.\d+\.\d+", base, re.I | re.ASCII):
            return "C:/Users/synthetic/.local/bin/claude.exe.old.1767225600000.4242"
        return "C:/Users/synthetic/.local/bin/claude.exe"
    if VERSION.fullmatch(base):
        return f"/home/synthetic/.local/share/claude/versions/{base}"
    return "/home/synthetic/.local/bin/claude"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--session", help="session UUID or unique prefix")
    parser.add_argument("--pid", type=int, help="PID of the live Claude process")
    parser.add_argument("--claude-home", default=str(Path.home() / ".claude"))
    parser.add_argument("--out", required=True, help="output directory (must not exist or be empty)")
    parser.add_argument("--window", type=int, default=128 * 1024, help="tail bytes always kept")
    parser.add_argument("--search", type=int, default=8 * 1024 * 1024, help="bytes searched for usage/boundary")
    parser.add_argument("--max-bytes", type=int, default=1024 * 1024, help="cap on the kept transcript range")
    parser.add_argument("--history", type=int, default=64 * 1024, help="synthetic filler bytes before the range")
    args = parser.parse_args(argv)
    if not args.session and not args.pid:
        parser.error("give --session or --pid")
    out = Path(args.out)
    if out.exists() and any(out.iterdir()):
        parser.error(f"{out} is not empty")
    home = Path(args.claude_home)

    registration = None
    for path in sorted(glob.glob(str(home / "sessions" / "*.json"))):
        try:
            data = json.loads(Path(path).read_bytes()[: 256 * 1024])
        except (OSError, ValueError):
            continue
        if not isinstance(data, dict):
            continue
        sid = data.get("sessionId")
        if (args.pid and data.get("pid") == args.pid) or (args.session and isinstance(sid, str) and sid.startswith(args.session)):
            registration = data
            break
    session = (registration or {}).get("sessionId") or args.session
    if not isinstance(session, str) or not UUID.fullmatch(session):
        print("could not resolve a full session UUID; pass --session with the complete ID", file=sys.stderr)
        return 2
    pid = args.pid or (registration or {}).get("pid")
    valid_pid = isinstance(pid, int) and not isinstance(pid, bool) and 0 < pid < 2**32
    token, platform, exe = process_token(pid) if valid_pid else (None, sys.platform, None)

    transcripts = glob.glob(str(home / "projects" / "*" / f"{glob.escape(session)}.jsonl"))
    if len(transcripts) != 1:
        print(f"expected one transcript, found {len(transcripts)}", file=sys.stderr)
        return 2
    path = transcripts[0]
    size = os.path.getsize(path)
    cut = find_cut(path, size, args.window, args.search)
    truncated = size - cut > args.max_bytes
    if truncated:
        cut = find_cut(path, size, args.max_bytes, args.max_bytes)
    with open(path, "rb") as fh:
        fh.seek(cut)
        kept = fh.read(size - cut)
    lines = kept.split(b"\n")
    trailing_newline = kept.endswith(b"\n")
    if trailing_newline:
        lines = lines[:-1]
    records = []
    for line in lines:
        try:
            rec = json.loads(line)
        except ValueError:
            rec = None
        records.append(rec if isinstance(rec, dict) else None)
    # One anchor for the transcript and the registration: the newest of all
    # their times becomes the synthetic epoch, so no absolute time survives
    # and the intervals between them are kept.
    stamps = [stamp for rec in records if rec is not None and (stamp := ts_ms(rec.get("timestamp"))) is not None]
    stamps += [stamp for key in ("startedAt", "statusUpdatedAt")
               if (stamp := ts_ms((registration or {}).get(key))) is not None]
    newest = max(stamps) if stamps else SYNTHETIC_EPOCH_MS
    shift = newest - SYNTHETIC_EPOCH_MS
    mapper = Mapper()
    body = []
    for line, rec in zip(lines, records):
        if rec is not None:
            body.append(padded(sanitize_record(rec, session, mapper, shift), len(line)))
        else:
            # Keep an invalid or partial record as invalid bytes of equal size.
            body.append(b"{\"_invalid\":\"" + b"x" * max(0, len(line) - 14))
    history = []
    remaining = min(args.history, cut)
    while remaining > 0:
        take = min(HISTORY_FILLER_LINE, remaining)
        history.append(padded({"type": "user", "timestamp": iso(SYNTHETIC_EPOCH_MS - 86_400_000)}, take - 1))
        remaining -= take
    transcript_bytes = b"\n".join(history + body) + (b"\n" if trailing_newline or not body else b"")

    project = out / "claude" / "projects" / "-synthetic-project"
    project.mkdir(parents=True, exist_ok=True)
    (project / f"{SYNTHETIC_SESSION}.jsonl").write_bytes(transcript_bytes)

    manifest = build_manifest(platform, exe, {
        "history_skipped": cut > 0, "kept_bytes": len(kept), "history_filler_bytes": min(args.history, cut),
        "records": len(lines), "truncated": truncated})
    if registration:
        clean, pid_domain, same = sanitize_registration(
            registration, token, synthetic_token_for(manifest["platform"]), shift)
        (out / "claude" / "sessions").mkdir(parents=True, exist_ok=True)
        (out / "claude" / "sessions" / f"{SYNTHETIC_PID}.json").write_text(json.dumps(clean, indent=2) + "\n")
        manifest["registration_file"] = f"claude/sessions/{SYNTHETIC_PID}.json"
        manifest["registration_matched_live_process"] = same
        manifest["pid_domain"] = pid_domain
    base = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "ttam" / "claude-statusline"
    cache = base / f"{session}.json"
    if cache.is_file():
        try:
            entry = sanitize_statusline(json.loads(cache.read_bytes()[: 64 * 1024]))
            (out / "statusline.json").write_text(json.dumps(entry, indent=2) + "\n")
            manifest["statusline_file"] = "statusline.json"
        except (OSError, ValueError):
            pass
    (out / "fixture.json").write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"wrote {out} ({len(transcript_bytes)} transcript bytes, {len(lines)} records"
          f"{', truncated' if truncated else ''}). Local diagnostic material: do not commit it.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
