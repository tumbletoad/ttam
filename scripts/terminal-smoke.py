#!/usr/bin/env python3
"""Developer smoke test: real PTY input, resize, quit and signal restoration."""
import argparse
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time

# The monitor's session leader: it reports the monitor's PID, then its exit status and whether the
# terminal's attributes are as before. The kernel may revoke a terminal once its session leader
# exits and reset its attributes, as macOS does, so only a process that outlives the monitor in
# its session can still read them.
LEADER = r"""
import fcntl, os, subprocess, sys, termios
os.setsid()
fcntl.ioctl(0, termios.TIOCSCTTY, 0)
before = termios.tcgetattr(0)
report = os.fdopen(int(sys.argv[1]), "w")
monitor = subprocess.Popen(sys.argv[2:])
print(monitor.pid, file=report, flush=True)
code = monitor.wait()
print(code, int(termios.tcgetattr(0) == before), file=report, flush=True)
"""


def drain(fd, duration):
    end = time.monotonic() + duration
    data = bytearray()
    while time.monotonic() < end:
        if select.select([fd], [], [], min(0.05, end - time.monotonic()))[0]:
            try:
                chunk = os.read(fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            if b"\x1b[6n" in chunk:
                os.write(fd, b"\x1b[1;1R")  # Minimal terminal cursor-position reply.
            data.extend(chunk)
            if len(data) > 1024 * 1024:
                raise AssertionError("unexpectedly large demo terminal output")
    return bytes(data)


def exit_draining(proc, fd, timeout):
    """What `proc`'s terminal shows until it exits. A terminal's buffer is small, about 1 KiB on macOS, and a
    program blocked on a full one cannot write its restoration and exit."""
    end = time.monotonic() + timeout
    data = bytearray()
    while proc.poll() is None and time.monotonic() < end:
        data.extend(drain(fd, 0.05))
    proc.wait(timeout=0.1)
    return bytes(data + drain(fd, 0.2))


def case(binary, mode):
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    env = dict(os.environ, TERM="xterm-256color")
    reading, writing = os.pipe()
    leader = subprocess.Popen(
        [sys.executable, "-c", LEADER, str(writing), binary, "--demo"],
        stdin=slave, stdout=slave, stderr=slave, env=env, pass_fds=(writing,),
    )
    os.close(writing)
    report = os.fdopen(reading)
    pid = int(report.readline())
    try:
        output = drain(master, 1.2)
        # The summary diamond and the footer, not the brand word: at 100 columns
        # the summary drops "Agent Monitor" before any session count, by design.
        rendered = "◆".encode() in output and b"quit" in output
        assert rendered, f"terminal did not render the live view: {output[:500]!r}"
        if mode == "keys":
            os.write(master, b"/river\r")
            assert b"river" in drain(master, 0.3), "filter key input was not rendered"
            os.write(master, b"\x1b")
            drain(master, 0.2)
            for rows, cols in ((50, 200), (20, 60), (40, 160), (8, 24)):
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
                os.kill(pid, signal.SIGWINCH)
                assert drain(master, 0.3), f"no redraw after resizing to {cols}x{rows}"
                assert leader.poll() is None, f"monitor exited after resizing to {cols}x{rows}"
            os.write(master, b"q")
        else:
            os.kill(pid, signal.SIGTERM)
        output += exit_draining(leader, master, 3)
        code, restored = report.readline().split()
        assert code == "0", f"exit status {code}"
        assert restored == "1", "terminal attributes were not restored"
        assert b"\x1b[?1049l" in output, "alternate screen was not restored"
        return {"case": mode, "exit": 0, "attributes_restored": True, "alternate_screen_restored": True}
    finally:
        if leader.poll() is None:
            os.kill(pid, signal.SIGKILL)  # Only the test's own monitor, which its leader still waits for.
            leader.wait(timeout=3)
        report.close()
        os.close(master)
        os.close(slave)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    args = parser.parse_args()
    print(json.dumps([case(args.binary, "keys"), case(args.binary, "signal")], indent=2))
