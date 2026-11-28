#!/usr/bin/env python3
"""Linux developer smoke test: real PTY input, resize, quit and signal restoration."""
import argparse
import fcntl
import json
import os
import pty
import select
import signal
import struct
import subprocess
import termios
import time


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


def case(binary, mode):
    master, slave = pty.openpty()
    before = termios.tcgetattr(slave)
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 100, 0, 0))
    env = dict(os.environ, TERM="xterm-256color")
    def terminal_session():
        os.setsid()
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    proc = subprocess.Popen([binary, "--demo"], stdin=slave, stdout=slave, stderr=slave, env=env, preexec_fn=terminal_session)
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
                os.kill(proc.pid, signal.SIGWINCH)
                assert drain(master, 0.3), f"no redraw after resizing to {cols}x{rows}"
                assert proc.poll() is None, f"monitor exited after resizing to {cols}x{rows}"
            os.write(master, b"q")
        else:
            proc.send_signal(signal.SIGTERM)
        proc.wait(timeout=3)
        output += drain(master, 0.2)
        assert proc.returncode == 0, f"exit status {proc.returncode}"
        assert termios.tcgetattr(slave) == before, "terminal attributes were not restored"
        assert b"\x1b[?1049l" in output, "alternate screen was not restored"
        return {"case": mode, "exit": proc.returncode, "attributes_restored": True, "alternate_screen_restored": True}
    finally:
        if proc.poll() is None:
            proc.kill()  # Only the test's own monitor process.
            proc.wait(timeout=3)
        os.close(master)
        os.close(slave)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    args = parser.parse_args()
    print(json.dumps([case(args.binary, "keys"), case(args.binary, "signal")], indent=2))
