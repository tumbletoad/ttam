#!/usr/bin/env python3
"""Developer smoke test: real PTY input, resize, quit, signal restoration and a closed terminal."""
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

# The monitor's session leader: it reports the monitor's PID, then its exit status, whether the
# terminal's attributes are as before, and the input the monitor left, waited for up to the given
# seconds. The kernel may revoke a terminal once its session leader exits, discard its input and
# reset its attributes, as macOS does, so only a process that outlives the monitor in its session
# can still read them. It outlives a hangup too, which the kernel sends the session
# leader alone, so a closed terminal sends the monitor no signal unless the case does.
LEADER = r"""
import fcntl, os, select, signal, subprocess, sys, termios
os.setsid()
fcntl.ioctl(0, termios.TIOCSCTTY, 0)
signal.signal(signal.SIGHUP, lambda *_: None)
before = termios.tcgetattr(0)
report = os.fdopen(int(sys.argv[1]), "w")
monitor = subprocess.Popen(sys.argv[3:])
print(monitor.pid, file=report, flush=True)
code = monitor.wait()
try:
    restored = int(termios.tcgetattr(0) == before)
except termios.error:
    restored = -1
try:
    left = os.read(0, 1024) if select.select([0], [], [], float(sys.argv[2]))[0] else b""
except OSError:
    left = b""
print(code, restored, left.hex() or "-", file=report, flush=True)
"""

# How soon the monitor ends after its terminal closed: the view notices at its next draw, which
# the clock brings within a second.
CLOSED_BOUND = 2.0

# What tmux 3.4 answers to the start's questions: its name, by which the view knows that it brings a title back, and its
# attributes. The terminal of the other cases answers nothing.
ANSWERS = b"\x1bP>|tmux 3.4\x1b\\\x1b[?1;2;4c"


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
            data.extend(chunk)
            # A question the view would wait for: it must start and run without answers.
            assert b"\x1b[6n" not in data, "the view asked the terminal for the cursor position"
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
        [sys.executable, "-c", LEADER, str(writing), "3" if mode == "keys" else "0", binary, "--demo"],
        stdin=slave, stdout=slave, stderr=slave, env=env, pass_fds=(writing,),
    )
    os.close(writing)
    report = os.fdopen(reading)
    pid = int(report.readline())
    try:
        output = b""
        if mode == "keys":
            end = time.monotonic() + 3
            while b"\x1b[>q\x1b[c" not in output and time.monotonic() < end:
                output += drain(master, 0.01)
            os.write(master, ANSWERS)
        output += drain(master, 1.2)
        # The summary diamond and the footer, not the brand word: at 100 columns
        # the summary drops "Agent Monitor" before any session count, by design.
        rendered = "◆".encode() in output and b"quit" in output
        assert rendered, f"terminal did not render the live view: {output[:500]!r}"
        if mode in ("hangup", "closed"):
            os.close(master)
            master = None
            closed_at = time.monotonic()
            if mode == "hangup":
                try:
                    os.kill(pid, signal.SIGHUP)
                except ProcessLookupError:
                    pass  # The failed draw ended it first, and the leader reaped it.
            ended = select.select([report], [], [], CLOSED_BOUND)[0]
            assert ended, f"monitor still running {CLOSED_BOUND} s after its terminal closed"
            ended_after = round(time.monotonic() - closed_at, 2)
            line = report.readline().split()
            leader.wait(timeout=3)
            assert len(line) == 3, f"incomplete report from the session leader: {line}"
            # A hangup can lose the race to the draw that fails on the closed terminal.
            assert line[0] in ("0", "1"), f"exit status {line[0]}"
            return {"case": mode, "exit": int(line[0]), "ended_after_s": ended_after}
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
            end = time.monotonic() + 3
            while b"\x1b[?1049l" not in output and time.monotonic() < end:
                output += drain(master, 0.01)
            # Typed once the view gave the terminal back, while the monitor ends: the shell's input.
            os.write(master, b"after quit\n")
        else:
            os.kill(pid, signal.SIGTERM)
        output += exit_draining(leader, master, 3)
        code, restored, left = report.readline().split()
        assert code == "0", f"exit status {code}"
        assert restored == "1", "terminal attributes were not restored"
        assert b"\x1b[?1049l" in output, "alternate screen was not restored"
        first, last = output.find(b"\x1b]0;"), output.rfind(b"\x1b]0;")
        if mode == "keys":
            assert 0 <= output.find(b"\x1b[22;0t") < first, "the title was not kept before the first of the view"
            assert "\x1b]0;2 waiting · 7 working · TTAM\x07".encode() in output, "the title counts nobody"
            assert output.count(b"\x1b[23;0t") == 1 and last < output.find(b"\x1b[23;0t"), "the title was not restored once"
            assert left == b"after quit\n".hex(), f"input typed after quitting was taken, left: {left}"
        else:
            assert first < 0, "a terminal that may not bring its title back got another"
        return {"case": mode, "exit": 0, "attributes_restored": True, "alternate_screen_restored": True, "title": "restored" if mode == "keys" else "left alone"}
    finally:
        if leader.poll() is None:
            try:
                os.kill(pid, signal.SIGKILL)  # Only the test's own monitor, which its leader still waits for.
            except ProcessLookupError:
                pass  # The leader reaped it already.
            leader.kill()  # It may wait for input the case never typed.
            leader.wait(timeout=3)
        report.close()
        if master is not None:
            os.close(master)
        os.close(slave)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    args = parser.parse_args()
    modes = ("keys", "signal", "hangup", "closed")
    print(json.dumps([case(args.binary, mode) for mode in modes], indent=2))
