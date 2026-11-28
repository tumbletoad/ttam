#!/usr/bin/env python3
"""Dump raw TTAM detection evidence per source. Metadata only.

Sources: candidate processes, Claude session registrations, the Claude
statusline cache, Claude transcript metadata, Claude workflow runs (summary
status, journal event counts, open members' transcript identity and start
against the live process start), Codex identity/liveness rows and Codex
rollout context metadata (identity fields, record-type counts, token numbers
and the latest turn start).
Message content, titles, prompts and tool arguments are never read into the
output. Command lines are reduced to flags, session UUIDs and a few enum-like
values. The output is for local debugging; do not commit it.

This is deliberately not a second implementation of TTAM's inference. It uses
small independent parsers so `diff.py` can compare the two.
"""

from __future__ import annotations

import argparse
import contextlib
import glob
import hashlib
import json
import os
import re
import socket
import sqlite3
import sys
import tempfile
import time
from pathlib import Path

UUID = re.compile(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")
VERSION = re.compile(r"^\d+(\.\d+){2,}$")
RENAMED_CLAUDE = re.compile(r"^claude\.exe\.old\.\d+\.\d+$", re.I)
# Flags whose values are enum-like and safe to show. Every other value is redacted.
SAFE_VALUE_FLAGS = {"--output-format", "--input-format", "--permission-mode", "--model", "--type"}
SESSION_FLAGS = {"--session-id", "--resume"}
# Flags shown by name. Anything else that starts with "-" may be prompt text
# (for example a dash-leading prompt), so it is redacted like a positional.
KNOWN_FLAGS = SESSION_FLAGS | SAFE_VALUE_FLAGS | {
    "-p", "--print", "-c", "--continue", "-r", "-m", "-s", "-C", "--cd", "--verbose", "--debug",
    "--dangerously-skip-permissions", "--allow-dangerously-skip-permissions", "--ide", "--no-daemon",
    "--electron", "--version", "-v", "-h", "--help", "--mcp-config", "--settings", "--add-dir",
    "--append-system-prompt", "--system-prompt", "--max-turns", "--fork-session", "--sandbox",
    "--include-partial-messages", "--replay-user-messages", "--strict-mcp-config", "--profile",
    "--permission-prompt-tool", "--allowedTools", "--disallowedTools", "--agents", "--config",
}
TAIL_HISTOGRAM_BYTES = 64 * 1024
DEFAULT_SEARCH_BYTES = 8 * 1024 * 1024
MAX_RECORD = 4 * 1024 * 1024

# Documented context windows (Anthropic model table, cached 2026-11-03). The
# `[1m]` model suffix means 1,000,000. Unlisted models stay unknown.
CONTEXT_WINDOWS = {
    "claude-fable-5-2": 1_000_000, "claude-fable-5-1": 1_000_000, "claude-fable-5": 1_000_000,
    "claude-mythos-5-2": 1_000_000, "claude-mythos-5-1": 1_000_000, "claude-mythos-5": 1_000_000,
    "claude-opus-5-5": 1_000_000, "claude-opus-5": 1_000_000, "claude-opus-4-8": 1_000_000,
    "claude-opus-4-7": 1_000_000, "claude-opus-4-6": 1_000_000, "claude-opus-4-5": 200_000,
    "claude-opus-4-1": 200_000, "claude-opus-4": 200_000,
    "claude-sonnet-5-5": 1_000_000, "claude-sonnet-5": 1_000_000, "claude-sonnet-4-6": 1_000_000,
    "claude-sonnet-4-5": 200_000, "claude-sonnet-4": 200_000,
    "claude-haiku-5-5": 1_000_000, "claude-haiku-4-5": 200_000,
}


def now_ms() -> int:
    return int(time.time() * 1000)


def ts_ms(value) -> int | None:
    """ISO-8601 or epoch (s/ms) timestamp to epoch milliseconds."""
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return int(value if value > 1e11 else value * 1000)
    if isinstance(value, str):
        if value.isdigit():
            return ts_ms(int(value))
        from datetime import datetime
        try:
            return int(datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp() * 1000)
        except ValueError:
            return None
    return None


def model_capacity(model: str | None) -> tuple[int | None, str | None]:
    if not model:
        return None, None
    if model.endswith("[1m]"):
        return 1_000_000, "model [1m] suffix"
    base = re.sub(r"\[.*\]$", "", model)
    base = re.sub(r"^(?:[a-z]{2,6}\.)?anthropic\.", "", base)  # Bedrock-style prefixes
    base = re.sub(r"(?:-v\d+:\d+|@\d{8}|-\d{8})$", "", base)  # date / Bedrock version suffixes
    window = CONTEXT_WINDOWS.get(base)
    return (window, f"model table ({base})") if window else (None, None)


# --------------------------------------------------------------------------
# Processes
# --------------------------------------------------------------------------

def classify(name: str, exe: str, args: list[str]) -> str | None:
    """Independent coarse classification. None means not a candidate."""
    exe_norm = exe.replace("\\", "/").lower()
    base = exe_norm.rsplit("/", 1)[-1]
    name_l = name.lower()
    desktop = ("anthropicclaude" in exe_norm or "claude-desktop" in exe_norm or "/claude.app/" in exe_norm
               or "windowsapps" in exe_norm and "claude" in exe_norm or "/programs/claude/" in exe_norm
               or "/appdata/local/claude/" in exe_norm or "/program files/claude/" in exe_norm
               or any(a.startswith("--type=") or a == "--electron" for a in args[1:]))
    if "claude" in name_l or "claude" in base or "/.local/share/claude/versions/" in exe_norm:
        if desktop:
            return "claude-desktop"
        if base in ("claude", "claude.exe") or RENAMED_CLAUDE.match(base) or RENAMED_CLAUDE.match(name_l):
            return "claude-cli"
        if "/.local/share/claude/versions/" in exe_norm and VERSION.match(base.removesuffix(".exe")):
            return "claude-cli"
        return "claude-other"
    if base.startswith(("codex", "code-mode-host")) or name_l.startswith(("codex", "code-mode-host")):
        if "windowsapps" in exe_norm and base.startswith("codex.exe"):
            return "codex-app"
        return "codex-cli" if base in ("codex", "codex.exe") else "codex-infra"
    if base.removesuffix(".exe") in ("node", "nodejs", "bun"):
        script = next((a for a in args[1:] if not a.startswith("-")), "")
        script = script.replace("\\", "/").lower()
        if script.endswith("/@anthropic-ai/claude-code/cli.js"):
            return "claude-cli"
        if script.endswith("/@openai/codex/bin/codex.js"):
            return "codex-cli"
    return None


def redact_args(args: list[str]) -> list[str]:
    """Flags, session UUIDs and enum-like values only. Never prompts or paths."""
    out: list[str] = []
    if args:
        out.append(re.split(r"[\\/]", args[0])[-1])
    skip_next = False
    positional_only = False
    for i, arg in enumerate(args[1:], start=1):
        if skip_next:
            skip_next = False
            continue
        if positional_only:
            out.append(f"<{len(arg)} chars>")
            continue
        if arg == "--":
            out.append(arg)
            positional_only = True
            continue
        if arg.startswith("-") and arg.partition("=")[0] not in KNOWN_FLAGS:
            out.append(f"<{len(arg)} chars>")
            continue
        if arg.startswith("-"):
            flag, eq, value = arg.partition("=")
            if eq:
                out.append(f"{flag}={shown_value(flag, value)}")
                continue
            out.append(flag)
            nxt = args[i + 1] if i + 1 < len(args) else None
            if nxt is not None and not nxt.startswith("-") and (flag in SESSION_FLAGS or flag in SAFE_VALUE_FLAGS):
                out.append(shown_value(flag, nxt))
                skip_next = True
            continue
        if arg.replace("\\", "/").lower().endswith(("/@anthropic-ai/claude-code/cli.js", "/@openai/codex/bin/codex.js")):
            out.append(".../" + "/".join(arg.replace("\\", "/").split("/")[-3:]))
        elif arg in ("app-server", "exec", "exec-server", "mcp-server", "proto", "resume"):
            out.append(arg)
        else:
            out.append(f"<{len(arg)} chars>")
    return out


def shown_value(flag: str, value: str) -> str:
    if flag in SESSION_FLAGS:
        return value if UUID.match(value) else f"<{len(value)} chars>"
    if flag in SAFE_VALUE_FLAGS and re.fullmatch(r"[A-Za-z0-9._\[\]:-]{1,64}", value):
        return value
    return f"<{len(value)} chars>"


def session_flag(args: list[str]) -> tuple[str | None, str | None]:
    for i, arg in enumerate(args):
        for flag in ("--session-id", "--resume"):
            value = None
            if arg == flag and i + 1 < len(args):
                value = args[i + 1]
            elif arg.startswith(flag + "="):
                value = arg.split("=", 1)[1]
            if value and UUID.match(value):
                return value.lower(), flag
    return None, None


def linux_processes() -> list[dict]:
    procs = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            with open(f"/proc/{pid}/stat", "rb") as fh:
                stat = fh.read().decode("utf-8", "replace")
            comm = stat[stat.index("(") + 1: stat.rindex(")")]
            fields = stat[stat.rindex(")") + 2:].split()
            state, ppid, ticks = fields[0], int(fields[1]), int(fields[19])
        except (OSError, ValueError, IndexError):
            continue
        try:
            exe = os.readlink(f"/proc/{pid}/exe").removesuffix(" (deleted)")
        except OSError:
            exe = ""
        try:
            with open(f"/proc/{pid}/cmdline", "rb") as fh:
                args = [a.decode("utf-8", "replace") for a in fh.read().split(b"\0") if a]
        except OSError:
            args = []
        kind = classify(comm, exe, args)
        if kind is None:
            continue
        try:
            boot = float(open("/proc/stat").read().split("btime ")[1].split()[0])
            started_ms = int((boot + ticks / os.sysconf("SC_CLK_TCK")) * 1000)
        except (OSError, ValueError, IndexError):
            started_ms = None
        procs.append({"pid": pid, "ppid": ppid, "token": ticks, "token_kind": "linux start ticks",
                      "started_at_ms": started_ms, "state": state, "name": comm, "exe": exe, "kind": kind,
                      "args": args})
    return procs


def windows_processes() -> list[dict]:
    import ctypes
    import ctypes.wintypes as wt

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    ntdll = ctypes.WinDLL("ntdll")
    shell32 = ctypes.WinDLL("shell32")

    class ENTRY(ctypes.Structure):
        _fields_ = [("dwSize", wt.DWORD), ("cntUsage", wt.DWORD), ("th32ProcessID", wt.DWORD),
                    ("th32DefaultHeapID", ctypes.c_size_t), ("th32ModuleID", wt.DWORD),
                    ("cntThreads", wt.DWORD), ("th32ParentProcessID", wt.DWORD),
                    ("pcPriClassBase", ctypes.c_long), ("dwFlags", wt.DWORD), ("szExeFile", wt.WCHAR * 260)]

    class USTR(ctypes.Structure):
        _fields_ = [("Length", wt.USHORT), ("MaximumLength", wt.USHORT), ("Buffer", ctypes.c_void_p)]

    k32.CreateToolhelp32Snapshot.restype = wt.HANDLE
    k32.CreateToolhelp32Snapshot.argtypes = [wt.DWORD, wt.DWORD]
    k32.Process32FirstW.argtypes = [wt.HANDLE, ctypes.POINTER(ENTRY)]
    k32.Process32NextW.argtypes = [wt.HANDLE, ctypes.POINTER(ENTRY)]
    k32.OpenProcess.restype = wt.HANDLE
    k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    k32.CloseHandle.argtypes = [wt.HANDLE]
    k32.GetProcessTimes.argtypes = [wt.HANDLE] + [ctypes.POINTER(wt.FILETIME)] * 4
    k32.QueryFullProcessImageNameW.argtypes = [wt.HANDLE, wt.DWORD, wt.LPWSTR, ctypes.POINTER(wt.DWORD)]
    k32.LocalFree.argtypes = [ctypes.c_void_p]
    ntdll.NtQueryInformationProcess.argtypes = [wt.HANDLE, ctypes.c_int, ctypes.c_void_p, wt.ULONG,
                                                ctypes.POINTER(wt.ULONG)]
    shell32.CommandLineToArgvW.restype = ctypes.POINTER(wt.LPWSTR)
    shell32.CommandLineToArgvW.argtypes = [wt.LPCWSTR, ctypes.POINTER(ctypes.c_int)]

    snap = k32.CreateToolhelp32Snapshot(0x2, 0)
    entries = []
    entry = ENTRY()
    entry.dwSize = ctypes.sizeof(ENTRY)
    ok = k32.Process32FirstW(snap, ctypes.byref(entry))
    while ok:
        entries.append((entry.th32ProcessID, entry.th32ParentProcessID, entry.szExeFile))
        ok = k32.Process32NextW(snap, ctypes.byref(entry))
    k32.CloseHandle(snap)

    procs = []
    for pid, ppid, image in entries:
        lowered = image.lower()
        if not any(k in lowered for k in ("claude", "codex", "code-mode-host", "node", "bun")):
            continue
        handle = k32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            procs.append({"pid": pid, "ppid": ppid, "name": image, "error": f"OpenProcess failed ({ctypes.get_last_error()})"})
            continue
        try:
            times = [wt.FILETIME() for _ in range(4)]
            token = None
            if k32.GetProcessTimes(handle, *[ctypes.byref(t) for t in times]):
                token = (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
            size = wt.DWORD(32768)
            buf = ctypes.create_unicode_buffer(size.value)
            exe = buf.value if k32.QueryFullProcessImageNameW(handle, 0, buf, ctypes.byref(size)) else ""
            args: list[str] = []
            need = wt.ULONG(0)
            ntdll.NtQueryInformationProcess(handle, 60, None, 0, ctypes.byref(need))
            if need.value:
                raw = ctypes.create_string_buffer(need.value)
                if ntdll.NtQueryInformationProcess(handle, 60, raw, need, ctypes.byref(need)) == 0:
                    ustr = USTR.from_buffer(raw)
                    line = ctypes.wstring_at(ustr.Buffer, ustr.Length // 2) if ustr.Buffer else ""
                    argc = ctypes.c_int(0)
                    argv = shell32.CommandLineToArgvW(line, ctypes.byref(argc))
                    if argv:
                        args = [argv[i] for i in range(argc.value)]
                        k32.LocalFree(argv)
        finally:
            k32.CloseHandle(handle)
        kind = classify(image, exe, args)
        if kind is None:
            continue
        started_ms = (token - 116444736000000000) // 10000 if token else None
        procs.append({"pid": pid, "ppid": ppid, "token": token, "token_kind": "windows creation FILETIME",
                      "started_at_ms": started_ms, "name": image, "exe": exe, "kind": kind, "args": args})
    return procs


def processes() -> list[dict]:
    if sys.platform.startswith("linux"):
        return linux_processes()
    if sys.platform == "win32":
        return windows_processes()
    return []


def expected_pid_domain() -> dict:
    if sys.platform.startswith("linux"):
        machine = None
        for path in ("/etc/machine-id", "/var/lib/dbus/machine-id"):
            try:
                machine = open(path).read().strip() or None
                break
            except OSError:
                continue
        try:
            ns = os.readlink("/proc/self/ns/pid")
        except OSError:
            ns = None
        return {"platform": "linux", "host": machine, "namespace": ns}
    if sys.platform == "win32":
        return {"platform": "win32", "host": socket.gethostname().lower(), "namespace": None}
    return {"platform": sys.platform, "host": None, "namespace": None}


def pid_domain_verdict(domain, expected: dict) -> str:
    if not isinstance(domain, str):
        return "absent"
    platform, _, rest = domain.partition(":")
    if platform != expected["platform"]:
        return "other platform"
    if platform == "linux":
        host, _, ns = rest.partition(":pid:")
        if expected["host"] and host != expected["host"]:
            return "other machine-id"
        if expected["namespace"] and ns and f"pid:{ns}" != expected["namespace"]:
            return "other pid namespace"
        return "match"
    if expected["host"] and rest.split(".")[0].lower() != expected["host"].split(".")[0]:
        return "other host"
    return "match"


# --------------------------------------------------------------------------
# Claude
# --------------------------------------------------------------------------

def claude_homes(extra: list[str]) -> list[Path]:
    homes = [Path.home() / ".claude"]
    if os.environ.get("CLAUDE_CONFIG_DIR"):
        homes.append(Path(os.environ["CLAUDE_CONFIG_DIR"]))
    homes += [Path(p) for p in extra]
    seen, out = set(), []
    for home in homes:
        key = str(home.resolve()) if home.exists() else str(home)
        if key not in seen:
            seen.add(key)
            out.append(home)
    return out


def registrations(home: Path, procs: list[dict], expected: dict) -> list[dict]:
    by_pid = {p["pid"]: p for p in procs if "token" in p}
    out = []
    for path in sorted(glob.glob(str(home / "sessions" / "*.json"))):
        item = {"file": os.path.basename(path)}
        try:
            with open(path, "rb") as fh:
                data = json.loads(fh.read(256 * 1024))
        except (OSError, ValueError) as exc:
            item["error"] = type(exc).__name__
            out.append(item)
            continue
        if not isinstance(data, dict):
            item["error"] = "not an object"
            out.append(item)
            continue
        # pidDomain holds the host name or machine ID: report presence and the
        # match verdict, never the value.
        item["pidDomainPresent"] = isinstance(data.get("pidDomain"), str)
        for key in ("pid", "sessionId", "procStart", "kind", "entrypoint", "status", "version"):
            if key in data and isinstance(data[key], (str, int, float, bool)) or data.get(key) is None and key in data:
                item[key] = data.get(key)
        item["procStartType"] = type(data.get("procStart")).__name__
        item["startedAt"] = ts_ms(data.get("startedAt"))
        item["statusUpdatedAt"] = ts_ms(data.get("statusUpdatedAt"))
        proc = by_pid.get(data.get("pid")) if isinstance(data.get("pid"), int) else None
        if proc is None:
            item["match"] = "no live candidate process with this PID"
        elif proc["kind"] != "claude-cli":
            item["match"] = f"PID belongs to a {proc['kind']} process"
        else:
            try:
                proc_start = int(str(data.get("procStart")))
            except ValueError:
                proc_start = None
            domain = pid_domain_verdict(data.get("pidDomain"), expected)
            item["pidDomainVerdict"] = domain
            if proc_start is None:
                item["match"] = "procStart missing or not decimal"
            elif proc_start != proc["token"]:
                item["match"] = f"procStart differs from {proc['token_kind']} {proc['token']}"
            elif domain not in ("match", "absent"):
                item["match"] = f"pidDomain {domain}"
            else:
                item["match"] = "exact"
        out.append(item)
    return out


def statusline_cache() -> dict:
    base = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache")
    directory = base / "ttam" / "claude-statusline"
    result = {"directory_exists": directory.is_dir(), "entries": []}
    if not directory.is_dir():
        return result
    for path in sorted(directory.glob("*.json")):
        try:
            data = json.loads(path.read_bytes()[: 64 * 1024 + 1])
        except (OSError, ValueError) as exc:
            result["entries"].append({"file": path.name, "error": type(exc).__name__})
            continue
        written = ts_ms(data.get("written_at")) if isinstance(data, dict) else None
        result["entries"].append({
            "session_id": data.get("session_id") if isinstance(data, dict) else None,
            "written_at": written,
            "age_s": (now_ms() - written) // 1000 if written else None,
            "context_window_size": data.get("context_window_size") if isinstance(data, dict) else None,
            "has_rate_limits": isinstance(data, dict) and isinstance(data.get("rate_limits"), dict),
        })
    return result


def locate_transcripts(home: Path, session: str) -> list[str]:
    return sorted(glob.glob(str(home / "projects" / "*" / f"{glob.escape(session)}.jsonl")))


def usage_total(usage: dict) -> int:
    return sum(int(usage.get(k) or 0) for k in (
        "input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens", "output_tokens"))


def scan_backwards(path: str, limit: int):
    """Yield (offset, line) from the end, newest first, bounded by `limit` bytes."""
    size = os.path.getsize(path)
    floor = max(0, size - limit)
    with open(path, "rb") as fh:
        end = size
        carry = b""
        while end > floor:
            start = max(floor, end - 1024 * 1024)
            fh.seek(start)
            data = fh.read(end - start) + carry
            lines = data.split(b"\n")
            # The first piece is a fragment unless the chunk starts the file.
            carry = lines.pop(0) if start > 0 else b""
            position = start + (len(carry) + 1 if start > 0 else 0)
            offsets = []
            for line in lines:
                offsets.append(position)
                position += len(line) + 1
            for line, at in zip(reversed(lines), reversed(offsets)):
                if line and len(line) <= MAX_RECORD:
                    yield at, line
            if len(carry) > MAX_RECORD:
                carry = b""
            end = start


def transcript_metadata(path: str, search: int) -> dict:
    size = os.path.getsize(path)
    meta = {"bytes": size, "mtime_ms": int(os.path.getmtime(path) * 1000), "searched_bytes": min(size, search),
            "last_assistant_usage": None, "last_compact_boundary": None, "last_model": None,
            "synthetic_assistant_records": 0, "tail_types": {}}
    hist: dict[str, int] = {}
    for offset, line in scan_backwards(path, search):
        tail = size - offset <= TAIL_HISTOGRAM_BYTES
        interesting = b'"assistant"' in line or b"compact_boundary" in line
        if not tail and not interesting:
            continue
        try:
            rec = json.loads(line)
        except ValueError:
            if tail:
                hist["<invalid>"] = hist.get("<invalid>", 0) + 1
            continue
        if not isinstance(rec, dict):
            continue
        kind = str(rec.get("type"))
        if tail:
            label = kind + ("/" + str(rec.get("subtype")) if rec.get("subtype") else "")
            hist[label] = hist.get(label, 0) + 1
        if kind == "system" and rec.get("subtype") == "compact_boundary" and meta["last_compact_boundary"] is None:
            cm = rec.get("compactMetadata") if isinstance(rec.get("compactMetadata"), dict) else {}
            meta["last_compact_boundary"] = {
                "bytes_from_end": size - offset, "timestamp_ms": ts_ms(rec.get("timestamp")),
                "trigger": cm.get("trigger") if isinstance(cm.get("trigger"), str) else None,
                "preTokens": cm.get("preTokens"), "postTokens": cm.get("postTokens")}
        if kind != "assistant":
            continue
        msg = rec.get("message") if isinstance(rec.get("message"), dict) else {}
        model = msg.get("model") if isinstance(msg.get("model"), str) else None
        synthetic = rec.get("isApiErrorMessage") is True or (model or "").startswith("<")
        if synthetic:
            meta["synthetic_assistant_records"] += 1
            continue
        if model and meta["last_model"] is None:
            meta["last_model"] = model
        usage = msg.get("usage") if isinstance(msg.get("usage"), dict) else None
        if usage and meta["last_assistant_usage"] is None:
            meta["last_assistant_usage"] = {
                "bytes_from_end": size - offset, "timestamp_ms": ts_ms(rec.get("timestamp")), "model": model,
                "input_tokens": usage.get("input_tokens"), "cache_read_input_tokens": usage.get("cache_read_input_tokens"),
                "cache_creation_input_tokens": usage.get("cache_creation_input_tokens"),
                "output_tokens": usage.get("output_tokens"), "context_tokens": usage_total(usage)}
        if meta["last_assistant_usage"] and meta["last_model"] and size - offset > TAIL_HISTOGRAM_BYTES:
            break
    meta["tail_types"] = hist
    return meta


def expected_context(meta: dict | None, statusline: dict | None) -> dict:
    """Independent expectation: newest of assistant usage and compact boundary."""
    out = {"tokens": None, "tokens_source": None, "capacity": None, "capacity_source": None}
    if not meta:
        return out
    usage, boundary = meta.get("last_assistant_usage"), meta.get("last_compact_boundary")
    if usage and (not boundary or (usage["timestamp_ms"] or 0) >= (boundary["timestamp_ms"] or 0)):
        out["tokens"], out["tokens_source"] = usage["context_tokens"], "latest assistant usage"
    elif boundary and isinstance(boundary.get("postTokens"), int):
        out["tokens"], out["tokens_source"] = boundary["postTokens"], "compact boundary postTokens"
    if statusline and isinstance(statusline.get("context_window_size"), int) and statusline["context_window_size"] > 0:
        out["capacity"], out["capacity_source"] = statusline["context_window_size"], "statusline cache"
    else:
        capacity, source = model_capacity(meta.get("last_model"))
        if capacity and (out["tokens"] or 0) <= capacity:
            out["capacity"], out["capacity_source"] = capacity, source
    return out


WORKFLOW_TERMINAL = {"completed", "killed", "failed", "cancelled", "canceled", "finished", "done", "error"}
JOURNAL_LIMIT = 4 * 1024 * 1024
SUMMARY_LIMIT = 4 * 1024 * 1024
HEADER_LIMIT = 1024 * 1024


def first_record(path: str) -> dict:
    """Identity fields of a member transcript's first record (bounded)."""
    with open(path, "rb") as fh:
        line = fh.readline(HEADER_LIMIT)
    if not line.endswith(b"\n") and len(line) >= HEADER_LIMIT:
        return {"header": "over limit"}
    try:
        rec = json.loads(line)
    except ValueError:
        return {"header": "invalid"}
    if not isinstance(rec, dict):
        return {"header": "invalid"}
    return {"header": "ok", "sessionId": rec.get("sessionId"), "agentId": rec.get("agentId"),
            "first_ms": ts_ms(rec.get("timestamp"))}


def newest_record_ms(path: str) -> int | None:
    newest = None
    for _, line in scan_backwards(path, TAIL_HISTOGRAM_BYTES):
        try:
            rec = json.loads(line)
        except ValueError:
            continue
        at = ts_ms(rec.get("timestamp")) if isinstance(rec, dict) else None
        if at:
            newest = max(newest or 0, at)
    return newest


def workflow_runs(transcript: str, session: str, started_ms: int | None) -> dict:
    """Workflow runs of one session: summary status, journal events and member
    identity against the live process start. IDs, counts and times only."""
    session_dir = Path(transcript[: -len(".jsonl")])
    runs_dir, summaries = session_dir / "subagents" / "workflows", session_dir / "workflows"
    out = {"runs": 0, "summaries": {}, "history": {}, "candidates": []}
    if not runs_dir.is_dir() and not summaries.is_dir():
        return out
    names = sorted({p.name for p in runs_dir.iterdir() if p.is_dir()} if runs_dir.is_dir() else set())
    names += sorted({p.stem for p in summaries.glob("*.json")} - set(names)) if summaries.is_dir() else []
    out["runs"] = len(names)

    def before_start(path: Path) -> bool | None:
        if not started_ms or not path.exists():
            return None
        return int(path.stat().st_mtime * 1000) < started_ms

    for run in names:
        summary_path, journal_path = summaries / f"{run}.json", runs_dir / run / "journal.jsonl"
        status = None
        if summary_path.is_file():
            if summary_path.stat().st_size > SUMMARY_LIMIT:
                status = "<over limit>"
            else:
                try:
                    data = json.loads(summary_path.read_bytes())
                    status = data.get("status") if isinstance(data, dict) else "<invalid>"
                except ValueError:
                    status = "<invalid>"
            out["summaries"][str(status)] = out["summaries"].get(str(status), 0) + 1
            if status in WORKFLOW_TERMINAL:
                key = "terminal summary"
                out["history"][key] = out["history"].get(key, 0) + 1
                continue
        events = {"launched": 0, "started": 0, "result": 0, "other": 0, "invalid": 0}
        starts, results = {}, set()
        if journal_path.is_file() and journal_path.stat().st_size <= JOURNAL_LIMIT:
            with open(journal_path, "rb") as fh:
                for line in fh:
                    try:
                        rec = json.loads(line)
                    except ValueError:
                        events["invalid"] += 1
                        continue
                    kind = rec.get("type") if isinstance(rec, dict) else None
                    events[kind if kind in events else "other"] += 1
                    pair = (rec.get("key"), rec.get("agentId")) if isinstance(rec, dict) else None
                    if kind == "started":
                        starts[pair] = rec.get("agentId")
                    elif kind == "result":
                        results.add(pair)
        open_ids = sorted(str(agent) for pair, agent in starts.items() if pair not in results)
        members = []
        for agent in open_ids:
            path = runs_dir / run / f"agent-{agent}.jsonl"
            if not path.is_file():
                members.append({"agent_id": agent, "transcript": False})
                continue
            header = first_record(str(path))
            newest = newest_record_ms(str(path))
            first = header.get("first_ms")
            members.append({
                "agent_id": agent, "transcript": True, "bytes": path.stat().st_size, "header": header["header"],
                "identity_matches": header.get("sessionId") == session and header.get("agentId") == agent,
                "first_ms": first,
                "first_before_process_start": (first < started_ms) if first and started_ms else None,
                "newest_age_s": (now_ms() - newest) // 1000 if newest else None,
            })
        current = [m for m in members if m.get("identity_matches") and m.get("first_before_process_start") is False]
        if status is not None:
            verdict = "nonterminal summary (summary rules apply)"
        elif not journal_path.is_file():
            verdict = "no journal"
        elif before_start(journal_path):
            verdict = "earlier incarnation (journal last written before the process started)"
        elif events["invalid"] or events["other"]:
            verdict = "journal has invalid or unknown records"
        elif not open_ids:
            verdict = "no summary, no started member without a result"
        elif current:
            verdict = f"running: {len(current)} member(s) of this process incarnation"
        else:
            verdict = "no summary; open members are unverified or from an earlier incarnation"
        if status is None and (verdict.startswith("earlier") or verdict.startswith("no summary, no")):
            out["history"][verdict] = out["history"].get(verdict, 0) + 1
            continue
        out["candidates"].append({"run": run, "summary_status": status, "journal_events": events,
                                  "journal_before_process_start": before_start(journal_path),
                                  "open_members": members, "probe_verdict": verdict})
    return out


def claude_sessions(home: Path, procs: list[dict], regs: list[dict], status: dict, search: int) -> list[dict]:
    """Probe's own liveness view: exact registration or a CLI session UUID."""
    sessions: dict[tuple[str, int], dict] = {}
    registered = set()
    for reg in regs:
        if reg.get("match") == "exact" and isinstance(reg.get("sessionId"), str) and UUID.match(reg["sessionId"]):
            key = (reg["sessionId"].lower(), reg["pid"])
            registered.add(reg["pid"])
            sessions[key] = {"provider": "claude", "session_id": key[0], "pid": reg["pid"],
                             "evidence": "registration PID + exact procStart", "entrypoint": reg.get("entrypoint")}
    for proc in procs:
        if proc.get("kind") != "claude-cli" or proc["pid"] in registered:
            continue
        session, flag = session_flag(proc.get("args", []))
        if session:
            sessions.setdefault((session, proc["pid"]), {
                "provider": "claude", "session_id": session, "pid": proc["pid"], "evidence": f"CLI {flag} UUID"})
    by_session = {e["session_id"]: e for e in status.get("entries", []) if isinstance(e.get("session_id"), str)}
    tokens = {p["pid"]: p.get("token") for p in procs}
    starts = {p["pid"]: p.get("started_at_ms") for p in procs}
    for item in sessions.values():
        item["token"] = tokens.get(item["pid"])
        paths = locate_transcripts(home, item["session_id"])
        item["transcripts_found"] = len(paths)
        meta = transcript_metadata(paths[0], search) if len(paths) == 1 else None
        item["transcript"] = meta
        item["context"] = expected_context(meta, by_session.get(item["session_id"]))
        item["workflows"] = (workflow_runs(paths[0], item["session_id"], starts.get(item["pid"]))
                             if len(paths) == 1 else None)
    return sorted(sessions.values(), key=lambda s: (s["session_id"], s["pid"]))


# --------------------------------------------------------------------------
# Codex
# --------------------------------------------------------------------------

def codex_homes(extra: list[str]) -> list[Path]:
    homes = [Path(os.environ["CODEX_HOME"])] if os.environ.get("CODEX_HOME") else [Path.home() / ".codex"]
    return homes + [Path(p) for p in extra]


def newest_database(home: Path, prefix: str) -> Path | None:
    best = None
    for path in home.glob(f"{prefix}*.sqlite"):
        digits = path.name[len(prefix):-len(".sqlite")]
        if digits.isdigit() and (best is None or int(digits) > best[0]):
            best = (int(digits), path)
    return best[1] if best else None


def codex_owners(home: Path, procs: list[dict]) -> tuple[list[dict], str | None]:
    locks = home / "thread-writer-locks"
    owners = []
    codex = [p for p in procs if str(p.get("kind", "")).startswith("codex") and p.get("token")]
    if sys.platform.startswith("linux"):
        root = str(home.resolve()) if home.exists() else str(home)
        for proc in codex:
            try:
                fds = os.listdir(f"/proc/{proc['pid']}/fd")
            except OSError:
                continue
            for fd in fds:
                try:
                    target = os.readlink(f"/proc/{proc['pid']}/fd/{fd}")
                except OSError:
                    continue
                if not target.startswith(root + "/"):
                    continue
                name = os.path.basename(target)
                if os.path.dirname(target) == os.path.join(root, "thread-writer-locks") and name.endswith(".lock"):
                    sid = name[:-5]
                    evidence = "open writer lock"
                elif name.startswith("rollout-") and name.endswith(".jsonl"):
                    sid = name[-42:-6]
                    evidence = "open rollout"
                else:
                    continue
                if UUID.match(sid):
                    owners.append({"session_id": sid.lower(), "pid": proc["pid"], "token": proc["token"], "evidence": evidence})
        return owners, None
    if sys.platform == "win32":
        if not locks.is_dir():
            return owners, "no thread-writer-locks directory"
        return windows_lock_owners(locks, codex), None
    return owners, "ownership probing unsupported on this platform"


def windows_lock_owners(locks: Path, codex: list[dict]) -> list[dict]:
    import ctypes
    import ctypes.wintypes as wt

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    ntdll = ctypes.WinDLL("ntdll")

    class IDS(ctypes.Structure):  # FILE_PROCESS_IDS_USING_FILE_INFORMATION
        _fields_ = [("count", wt.ULONG), ("pids", ctypes.c_size_t * 128)]

    class IOSB(ctypes.Structure):
        _fields_ = [("status", ctypes.c_void_p), ("information", ctypes.c_size_t)]

    k32.CreateFileW.restype = wt.HANDLE
    k32.CreateFileW.argtypes = [wt.LPCWSTR, wt.DWORD, wt.DWORD, ctypes.c_void_p, wt.DWORD, wt.DWORD, wt.HANDLE]
    k32.OpenProcess.restype = wt.HANDLE
    k32.OpenProcess.argtypes = [wt.DWORD, wt.BOOL, wt.DWORD]
    k32.CloseHandle.argtypes = [wt.HANDLE]
    k32.GetProcessTimes.argtypes = [wt.HANDLE] + [ctypes.POINTER(wt.FILETIME)] * 4
    ntdll.NtQueryInformationFile.restype = ctypes.c_long
    ntdll.NtQueryInformationFile.argtypes = [wt.HANDLE, ctypes.POINTER(IOSB), ctypes.c_void_p, wt.ULONG, ctypes.c_int]
    invalid = wt.HANDLE(-1).value

    def token(pid: int) -> int | None:
        handle = k32.OpenProcess(0x1000, False, pid)  # PROCESS_QUERY_LIMITED_INFORMATION
        if not handle:
            return None
        try:
            times = [wt.FILETIME() for _ in range(4)]
            if not k32.GetProcessTimes(handle, *[ctypes.byref(t) for t in times]):
                return None
            if times[1].dwHighDateTime or times[1].dwLowDateTime:
                return None  # exited
            return (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
        finally:
            k32.CloseHandle(handle)

    candidates = {p["pid"]: p["token"] for p in codex}
    owners = []
    for path in sorted(locks.glob("*.lock"))[:256]:
        sid = path.stem
        if not UUID.match(sid):
            continue
        # Attribute access with full sharing, as ttam opens it: the agent's
        # opens never fail with a sharing violation. A classic delete stays
        # pending until this handle closes (see docs/design.md).
        handle = k32.CreateFileW(str(path), 0x80, 0x7, None, 3, 0, None)
        if handle in (None, invalid):
            continue
        ids, iosb = IDS(), IOSB()
        try:
            # 47 is FileProcessIdsUsingFileInformation.
            if ntdll.NtQueryInformationFile(handle, ctypes.byref(iosb), ctypes.byref(ids), ctypes.sizeof(ids), 47) < 0:
                continue
        finally:
            k32.CloseHandle(handle)
        for pid in sorted(set(ids.pids[: min(ids.count, 128)])):
            # The PID may have been reused since the query: a creation time
            # read now names the holder only when it is the candidate's own.
            verified = pid in candidates and token(pid) == candidates[pid]
            owners.append({"session_id": sid.lower(), "pid": pid,
                           "token": candidates[pid] if verified else None,
                           "evidence": "open writer lock", "candidate_process": verified})
    return owners


def open_shared(path: Path):
    """`path` opened for reading without refusing its writer a write, rename
    or delete, which Python's own open refuses on Windows."""
    if sys.platform != "win32":
        return open(path, "rb")
    import ctypes
    import ctypes.wintypes as wt
    import msvcrt

    k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32.CreateFileW.restype = wt.HANDLE
    k32.CreateFileW.argtypes = [wt.LPCWSTR, wt.DWORD, wt.DWORD, ctypes.c_void_p, wt.DWORD, wt.DWORD, wt.HANDLE]
    # GENERIC_READ, shared for reading, writing and deleting, OPEN_EXISTING.
    handle = k32.CreateFileW(str(path), 0x80000000, 0x7, None, 3, 0, None)
    if handle in (None, wt.HANDLE(-1).value):
        error = ctypes.get_last_error()
        if error in (2, 3):  # ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND
            raise FileNotFoundError(path)
        raise ctypes.WinError(error)
    return os.fdopen(msvcrt.open_osfhandle(handle, os.O_RDONLY | os.O_BINARY), "rb")


# The most of a database and its -wal one copy takes, read a piece at a time.
COPY_LIMIT = 512 * 1024 * 1024
COPY_PIECE = 1024 * 1024


def pieces(f, limit: int):
    """The bytes of `f` from its start, a piece at a time, at most `limit`."""
    f.seek(0)
    total = 0
    while piece := f.read(COPY_PIECE):
        total += len(piece)
        if total > limit:
            raise sqlite3.OperationalError(f"the database and its -wal exceed the {limit}-byte copy limit")
        yield piece


def open_parts(db: Path) -> dict:
    """The database and its -wal opened for reading, `None` for one that is
    not there."""
    files = {}
    try:
        for suffix in ("", "-wal"):
            try:
                files[suffix] = open_shared(Path(f"{db}{suffix}"))
            except FileNotFoundError:
                files[suffix] = None
    except OSError:
        close_parts(files)
        raise
    return files


def close_parts(files: dict) -> None:
    for f in files.values():
        if f:
            f.close()


def identities(files: dict) -> dict:
    """Which file each part is, `None` for one that is not there."""
    return {suffix: f and (os.fstat(f.fileno()).st_dev, os.fstat(f.fileno()).st_ino)
            for suffix, f in files.items()}


def database_copy(db: Path, into: Path) -> Path:
    """A copy of `db` and its -wal in `into`, taken while neither changed.

    SQLite's own open, also a read-only one, changes a database in WAL mode
    and can make its writer wait (docs/design.md, Provider databases). TTAM
    reads through a VFS that only reads; this probe reads a copy instead,
    without the -shm, so that SQLite builds the index from the -wal and reads
    its last commit. As TTAM, it copies only a database in WAL mode with no
    rollback journal beside it: such a journal's writer changes the database
    file before it commits. After the copy both parts are opened again, and
    one that appeared, went or is another file, or whose bytes, size or times
    changed, drops the copy. With a -wal longer than its header this shows
    that the copy is one commit, what SQLite would recover from the files at
    some moment of the copy, which can be a commit whose COMMIT the provider is still
    waiting on or that then failed. With an empty or missing -wal only the
    times count commits: a provider that changes the database and changes it
    back to the same bytes during the copy, within one step of the file
    clock, is not seen (docs/design.md, Provider databases). On Windows
    Python's st_ctime is the creation time, so there the stamps carry no
    change time, and a writer or backup that sets the write time back is not
    seen either.
    """
    journal = Path(f"{db}-journal")
    copy = into / db.name
    for _ in range(5):
        for suffix in ("", "-wal", "-shm"):
            Path(f"{copy}{suffix}").unlink(missing_ok=True)
        files = {}
        try:
            before = stamps(db)
            files = open_parts(db)
            if files[""] is None:
                raise sqlite3.OperationalError("no database file")
            header = files[""].read(100)
            if len(header) < 100 or header[18:20] != b"\x02\x02" or journal.exists():
                raise sqlite3.OperationalError("the database is not in a mode the probe reads: WAL without a rollback journal")
            digests, left = {}, COPY_LIMIT
            for suffix, f in files.items():
                if f is None:
                    continue
                digest = hashlib.sha256()
                with open(f"{copy}{suffix}", "wb") as out:
                    for piece in pieces(f, left):
                        digest.update(piece)
                        out.write(piece)
                        left -= len(piece)
                digests[suffix] = digest.digest()
            if copied_still(db, identities(files), digests) and stamps(db) == before and not journal.exists():
                return copy
        finally:
            close_parts(files)
    raise sqlite3.OperationalError("the database changed during each copy")


def stamps(db: Path) -> tuple:
    """Which file each part of `db` is, its size and its times."""
    def stamp(path: str):
        try:
            s = os.stat(path)
        except FileNotFoundError:
            return None
        return s.st_dev, s.st_ino, s.st_size, s.st_mtime_ns, s.st_ctime_ns
    return tuple(stamp(f"{db}{suffix}") for suffix in ("", "-wal"))


def copied_still(db: Path, seen: dict, digests: dict) -> bool:
    """Whether the parts of `db` are the files `seen` named, with the bytes
    `digests` hold, the mode included."""
    try:
        files = open_parts(db)
    except OSError:
        # Windows refuses every open of a part being deleted.
        return False
    try:
        if identities(files) != seen:
            return False
        again = {}
        for suffix, f in files.items():
            if f is not None:
                digest = hashlib.sha256()
                for piece in pieces(f, COPY_LIMIT):
                    digest.update(piece)
                again[suffix] = digest.digest()
        return again == digests
    finally:
        close_parts(files)


@contextlib.contextmanager
def codex_databases(home: Path):
    """Per prefix, the home's newest database and a connection to a private
    copy of it, or what stopped the copy: one copy for every row of a
    report, so that its rows read one version."""
    with tempfile.TemporaryDirectory(prefix="ttam-probe-") as tmp, contextlib.ExitStack() as stack:
        copies = {}
        for prefix in ("state_", "thread_history_"):
            db = newest_database(home, prefix)
            try:
                copies[prefix] = (db, db and stack.enter_context(
                    contextlib.closing(sqlite3.connect(database_copy(db, Path(tmp))))))
            except (sqlite3.Error, OSError) as exc:
                copies[prefix] = (db, exc)
        yield copies


def connection(copy: tuple) -> sqlite3.Connection | None:
    """The copy's connection, `None` without a database; raises what stopped the copy."""
    if isinstance(copy[1], Exception):
        raise copy[1]
    return copy[1]


def codex_threads(state: tuple, ids: set[str], recent: int) -> dict:
    out = {"state_database": state[0].name if state[0] else None, "rows": [], "error": None}
    try:
        if conn := connection(state):
            return threads_rows(conn, ids, recent, out)
    except (sqlite3.Error, OSError) as exc:
        out["error"] = f"{type(exc).__name__}: {exc}"
    return out


def threads_rows(conn: sqlite3.Connection, ids: set[str], recent: int, out: dict) -> dict:
    cols = {r[1] for r in conn.execute("PRAGMA table_info(threads)")}
    wanted = [c for c in ("id", "created_at", "updated_at", "updated_at_ms", "model", "archived", "history_mode",
                          "source", "cli_version") if c in cols]
    if "id" not in cols:
        out["error"] = "threads table has no id column"
        return out
    order = "updated_at_ms" if "updated_at_ms" in cols else ("updated_at" if "updated_at" in cols else "rowid")
    rows = conn.execute(f"SELECT {', '.join(wanted)} FROM threads ORDER BY {order} DESC LIMIT ?", (recent,)).fetchall()
    for sid in ids:
        rows += conn.execute(f"SELECT {', '.join(wanted)} FROM threads WHERE id=?", (sid,)).fetchall()
    seen = set()
    for row in rows:
        item = dict(zip(wanted, row))
        if item["id"] in seen:
            continue
        seen.add(item["id"])
        if "rollout_path" in cols:
            path = conn.execute("SELECT rollout_path FROM threads WHERE id=?", (item["id"],)).fetchone()
            item["rollout_exists"] = bool(path and path[0] and os.path.exists(path[0]))
        item["owned"] = item["id"] in ids
        out["rows"].append(item)
    return out


CODEX_HEADER_BYTES = 64 * 1024
CODEX_TAIL_BYTES = 256 * 1024


def codex_context(databases: dict, sid: str) -> dict:
    """Expected native context for one live thread, from an independent parser.

    Reports field presence, sizes, record-type counts, timestamps and token
    numbers only. A reading is current when its timestamp is at or after the
    latest persisted turn start (`thread_turns.started_at`, Unix seconds).
    """
    out = {"rollout": None, "identity": None, "latest_turn": None, "newest_token_count": None,
           "tail_record_types": {}, "tokens": None, "capacity": None, "tokens_source": None,
           "capacity_source": None, "unknown_reason": None}
    path = None
    try:
        if state := connection(databases["state_"]):
            row = state.execute("SELECT rollout_path, history_mode, cli_version FROM threads WHERE id=?",
                                (sid,)).fetchone()
            if row:
                path = row[0]
                out["rollout"] = {"history_mode": row[1], "cli_version": row[2], "path_recorded": bool(row[0])}
        if history := connection(databases["thread_history_"]):
            row = history.execute("SELECT status, started_at, turn_id IS NOT NULL FROM thread_turns WHERE thread_id=? "
                                  "ORDER BY rollout_ordinal DESC LIMIT 1", (sid,)).fetchone()
            if row:
                out["latest_turn"] = {"status": row[0], "started_at_ms": row[1] * 1000 if isinstance(row[1], int) else ts_ms(row[1]),
                                      "has_turn_id": bool(row[2])}
    except (sqlite3.Error, OSError) as exc:
        out["unknown_reason"] = f"database: {type(exc).__name__}"
        return out
    if not path or not os.path.isfile(path):
        out["unknown_reason"] = "no rollout file"
        return out
    size = os.path.getsize(path)
    out["rollout"]["bytes"] = size
    with open(path, "rb") as f:
        header = f.read(CODEX_HEADER_BYTES)
        f.seek(max(0, size - CODEX_TAIL_BYTES))
        tail = f.read()
    first = header.split(b"\n", 1)
    identity = {"first_line_bytes": len(first[0]), "first_line_complete": len(first) > 1}
    try:
        record = json.loads(first[0]) if len(first) > 1 else None
    except ValueError:
        record = None
    payload = record.get("payload") if isinstance(record, dict) and isinstance(record.get("payload"), dict) else {}
    identity.update({"type": record.get("type") if isinstance(record, dict) else None,
                     "has_id": "id" in payload, "has_session_id": "session_id" in payload,
                     "id_is_thread": payload.get("id") == sid, "session_id_is_thread": payload.get("session_id") == sid})
    out["identity"] = identity
    types: dict[str, int] = {}
    newest = None
    for line in tail.split(b"\n")[1 if size > CODEX_TAIL_BYTES else 0:]:
        if not line:
            continue
        try:
            rec = json.loads(line)
        except ValueError:
            types["<partial or invalid>"] = types.get("<partial or invalid>", 0) + 1
            continue
        pay = rec.get("payload") if isinstance(rec.get("payload"), dict) else {}
        kind = f"{rec.get('type')}/{pay.get('type')}" if isinstance(pay.get("type"), str) else str(rec.get("type"))
        types[kind] = types.get(kind, 0) + 1
        info = pay.get("info")
        if kind == "event_msg/token_count" and isinstance(info, dict):
            last = info.get("last_token_usage") if isinstance(info.get("last_token_usage"), dict) else {}
            total = info.get("total_token_usage") if isinstance(info.get("total_token_usage"), dict) else {}
            newest = {"at_ms": ts_ms(rec.get("timestamp")), "last_total_tokens": last.get("total_tokens"),
                      "model_context_window": info.get("model_context_window"),
                      "cumulative_output_tokens": total.get("output_tokens")}
    out["tail_record_types"] = dict(sorted(types.items(), key=lambda kv: -kv[1]))
    out["newest_token_count"] = newest
    turn = out["latest_turn"]
    if not identity.get("id_is_thread") and not (not identity.get("has_id") and identity.get("session_id_is_thread")):
        out["unknown_reason"] = "rollout identity does not name this thread"
    elif not turn or turn.get("started_at_ms") is None:
        out["unknown_reason"] = "no persisted latest turn start"
    elif not newest or newest.get("at_ms") is None or newest.get("last_total_tokens") is None:
        out["unknown_reason"] = "no timestamped token_count with last_token_usage in the tail"
    elif newest["at_ms"] < turn["started_at_ms"]:
        out["unknown_reason"] = "newest token_count predates the latest turn start"
    else:
        out["tokens"] = newest["last_total_tokens"]
        out["tokens_source"] = "token_count.info.last_token_usage.total_tokens"
        if isinstance(newest.get("model_context_window"), int) and newest["model_context_window"] > 0:
            out["capacity"] = newest["model_context_window"]
            out["capacity_source"] = "token_count.info.model_context_window"
    return out


# --------------------------------------------------------------------------

def probe(args) -> dict:
    procs = processes()
    expected = expected_pid_domain()
    status = statusline_cache()
    report = {"probe_version": 1, "captured_at_ms": now_ms(), "platform": sys.platform,
              "pid_domain_expected": {"platform": expected["platform"],
                                      "host_known": bool(expected["host"]),
                                      "namespace": expected["namespace"]},
              "processes": [], "claude": [], "statusline": status, "codex": [], "sessions": []}
    for proc in procs:
        shown = {k: v for k, v in proc.items() if k != "args"}
        shown["args"] = redact_args(proc.get("args", []))
        if not args.paths:
            shown["exe"] = os.path.basename(proc.get("exe", "").replace("\\", "/")) if proc.get("exe") else ""
        report["processes"].append(shown)
    for home in claude_homes(args.claude_home):
        if not home.is_dir():
            report["claude"].append({"home": str(home) if args.paths else home.name, "exists": False})
            continue
        regs = registrations(home, procs, expected)
        sessions = claude_sessions(home, procs, regs, status, args.search_bytes)
        report["claude"].append({"home": str(home) if args.paths else home.name, "exists": True,
                                 "registrations": regs, "sessions": sessions})
        report["sessions"] += sessions
    for home in codex_homes(args.codex_home):
        if not home.is_dir():
            report["codex"].append({"home": str(home) if args.paths else home.name, "exists": False})
            continue
        owners, note = codex_owners(home, procs)
        live = {(o["session_id"], o["pid"]) for o in owners if o.get("candidate_process", True)}
        with codex_databases(home) as databases:
            threads = codex_threads(databases["state_"], {sid for sid, _ in live}, args.recent_threads)
            report["codex"].append({"home": str(home) if args.paths else home.name, "exists": True,
                                    "owners": owners, "ownership_note": note, "threads": threads})
            for sid, pid in sorted(live):
                report["sessions"].append({"provider": "codex", "session_id": sid, "pid": pid,
                                           "evidence": next(o["evidence"] for o in owners if (o["session_id"], o["pid"]) == (sid, pid)),
                                           "context": codex_context(databases, sid)})
    return report


def human(report: dict) -> str:
    lines = [f"TTAM probe — {report['platform']} — metadata only"]
    lines.append("\nProcesses:")
    for p in report["processes"]:
        lines.append(f"  {p.get('kind', '?'):<15} pid {p['pid']:<7} ppid {p.get('ppid')} token {p.get('token')} "
                     f"name {p.get('name')} exe {p.get('exe')}")
        lines.append(f"      args {' '.join(p.get('args', []))}")
    for home in report["claude"]:
        lines.append(f"\nClaude home {home['home']}: {'present' if home['exists'] else 'absent'}")
        for reg in home.get("registrations", []):
            lines.append(f"  registration {reg['file']}: pid {reg.get('pid')} session {reg.get('sessionId')} "
                         f"procStart {reg.get('procStart')!r} pidDomain {reg.get('pidDomainVerdict', '-')} "
                         f"entry {reg.get('entrypoint')} status {reg.get('status')} -> {reg.get('match', reg.get('error'))}")
    st = report["statusline"]
    lines.append(f"\nStatusline cache: {'present' if st['directory_exists'] else 'absent'}, {len(st['entries'])} entries")
    for e in st["entries"]:
        lines.append(f"  {e.get('session_id')} window {e.get('context_window_size')} age {e.get('age_s')} s")
    for home in report["codex"]:
        lines.append(f"\nCodex home {home['home']}: {'present' if home['exists'] else 'absent'}")
        if home.get("ownership_note"):
            lines.append(f"  ownership: {home['ownership_note']}")
        for o in home.get("owners", []):
            lines.append(f"  owner {o['session_id']} pid {o['pid']} ({o['evidence']})")
        t = home.get("threads", {})
        lines.append(f"  state db {t.get('state_database')} rows {len(t.get('rows', []))} {t.get('error') or ''}")
    lines.append("\nProbe-inferred live sessions:")
    for s in report["sessions"]:
        ctx = s.get("context") or {}
        lines.append(f"  {s['provider']:<6} {s['session_id']} pid {s['pid']} via {s['evidence']}")
        if s["provider"] == "claude":
            t = s.get("transcript") or {}
            u = t.get("last_assistant_usage") or {}
            b = t.get("last_compact_boundary") or {}
            lines.append(f"      transcripts {s['transcripts_found']} bytes {t.get('bytes')} model {t.get('last_model')} "
                         f"last usage {u.get('context_tokens')} at -{u.get('bytes_from_end')} B, "
                         f"boundary post {b.get('postTokens')} at -{b.get('bytes_from_end')} B")
            lines.append(f"      expected context {ctx.get('tokens')} ({ctx.get('tokens_source')}) "
                         f"capacity {ctx.get('capacity')} ({ctx.get('capacity_source')})")
            wf = s.get("workflows")
            if wf and wf["runs"]:
                history = ", ".join(f"{n} {k}" for k, n in sorted(wf["history"].items())) or "none"
                lines.append(f"      workflow runs {wf['runs']} | summaries {wf['summaries']} | history: {history}")
                for c in wf["candidates"]:
                    e = c["journal_events"]
                    lines.append(f"        run {c['run']} summary {c['summary_status']} journal launched {e['launched']} "
                                 f"started {e['started']} result {e['result']} other {e['other']} invalid {e['invalid']} "
                                 f"-> {c['probe_verdict']}")
                    for m in c["open_members"]:
                        lines.append(f"          member {m['agent_id']} header {m.get('header')} identity "
                                     f"{m.get('identity_matches')} first {m.get('first_ms')} before start "
                                     f"{m.get('first_before_process_start')} newest {m.get('newest_age_s')} s ago")
        elif s["provider"] == "codex":
            r, i, t, n = ctx.get("rollout") or {}, ctx.get("identity") or {}, ctx.get("latest_turn") or {}, ctx.get("newest_token_count") or {}
            lines.append(f"      rollout {r.get('history_mode')} {r.get('cli_version')} bytes {r.get('bytes')} | session_meta "
                         f"{i.get('first_line_bytes')} B id {i.get('has_id')}/{i.get('id_is_thread')} "
                         f"session_id {i.get('has_session_id')}/{i.get('session_id_is_thread')}")
            lines.append(f"      latest turn {t.get('status')} started {t.get('started_at_ms')} | newest token_count at "
                         f"{n.get('at_ms')} last {n.get('last_total_tokens')} window {n.get('model_context_window')}")
            lines.append(f"      expected context {ctx.get('tokens')} capacity {ctx.get('capacity')}"
                         + (f" (unknown: {ctx['unknown_reason']})" if ctx.get("unknown_reason") else ""))
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--json", action="store_true", help="print JSON instead of text")
    parser.add_argument("--claude-home", action="append", default=[], help="extra Claude home")
    parser.add_argument("--codex-home", action="append", default=[], help="extra Codex home")
    parser.add_argument("--search-bytes", type=int, default=DEFAULT_SEARCH_BYTES,
                        help="bounded backwards transcript search (default 8 MiB)")
    parser.add_argument("--recent-threads", type=int, default=10, help="newest Codex thread rows to list")
    parser.add_argument("--paths", action="store_true", help="show full executable and home paths")
    args = parser.parse_args()
    report = probe(args)
    print(json.dumps(report, indent=2) if args.json else human(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
