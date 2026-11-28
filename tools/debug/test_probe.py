#!/usr/bin/env python3
"""Self-test for probe.py: reading a provider's database changes nothing.

Runs with plain Python 3.10+ and the standard library only:

    python3 tools/debug/test_probe.py

A synthetic Codex home holds a state and a history database in WAL mode. The
probe reads them while their writer is open with a commit only its -wal holds,
and after the writer closed, which removed the -wal and -shm. Each time the
probe must give the newest commit and leave every file in the home, its
length, bytes and modification time, as it was, and create none. A database
in another mode, one with a rollback journal beside it, and one larger than a
copy takes are not read. A -wal that appears or is replaced while the probe
copies drops the copy.
"""

from __future__ import annotations

import sqlite3
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import probe  # noqa: E402

THREAD = "11111111-2222-4333-8444-555555555555"
# Bytes 120 to 135 of a -shm hold the lock bytes, which Windows enforces on
# reads.
LOCKS = range(120, 136)
THREADS = ("CREATE TABLE threads (id TEXT, updated_at INTEGER, model TEXT, rollout_path TEXT,"
           " history_mode TEXT, cli_version TEXT)")


def threads_of(home: Path) -> dict:
    with probe.codex_databases(home) as databases:
        return probe.codex_threads(databases["state_"], {THREAD}, 5)


def folder(home: Path) -> dict:
    files = {}
    for path in sorted(home.iterdir()):
        stat = path.stat()
        with open(path, "rb") as f:
            data = f.read(LOCKS.start) if path.name.endswith("-shm") else f.read()
            if path.name.endswith("-shm"):
                f.seek(LOCKS.stop)
                data += f.read()
        files[path.name] = (stat.st_size, stat.st_mtime_ns, data)
    return files


class ProbeReadsChangeNothing(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.home = Path(self.tmp.name) / "codex-home"
        self.home.mkdir()
        self.state = sqlite3.connect(self.home / "state_5.sqlite")
        self.history = sqlite3.connect(self.home / "thread_history_5.sqlite")
        for conn in (self.state, self.history):
            conn.execute("PRAGMA journal_mode=WAL")
            conn.execute("PRAGMA wal_autocheckpoint=0")
        self.state.execute(THREADS)
        self.state.execute("INSERT INTO threads VALUES (?, 1, 'old-model', '', 'paged', '0.0.1')", (THREAD,))
        self.history.execute(
            "CREATE TABLE thread_turns (thread_id TEXT, status TEXT, started_at INTEGER, turn_id TEXT,"
            " rollout_ordinal INTEGER)"
        )
        self.history.execute("INSERT INTO thread_turns VALUES (?, 'completed', 100, 't1', 1)", (THREAD,))
        for conn in (self.state, self.history):
            conn.commit()
        # Commits that only the -wal holds.
        self.state.execute("UPDATE threads SET model='new-model', updated_at=2")
        self.history.execute("INSERT INTO thread_turns VALUES (?, 'running', 200, 't2', 2)", (THREAD,))
        for conn in (self.state, self.history):
            conn.commit()

    def tearDown(self) -> None:
        self.close()
        self.tmp.cleanup()

    def close(self) -> None:
        for conn in (self.state, self.history):
            conn.close()

    def check(self) -> None:
        before = folder(self.home)
        with probe.codex_databases(self.home) as databases:
            threads = probe.codex_threads(databases["state_"], {THREAD}, 5)
            context = probe.codex_context(databases, THREAD)
        self.assertEqual(folder(self.home), before)
        self.assertIsNone(threads["error"])
        self.assertEqual([row["model"] for row in threads["rows"]], ["new-model"])
        self.assertEqual(context["latest_turn"]["status"], "running")

    def test_a_read_while_the_writer_is_open(self) -> None:
        self.assertTrue((self.home / "state_5.sqlite-wal").exists())
        self.check()

    def test_a_read_after_the_writer_closed(self) -> None:
        self.close()
        self.assertFalse((self.home / "state_5.sqlite-wal").exists())
        self.check()

    def test_every_row_of_one_report_reads_the_same_version(self) -> None:
        with probe.codex_databases(self.home) as databases:
            first = probe.codex_context(databases, THREAD)
            self.history.execute("INSERT INTO thread_turns VALUES (?, 'running', 300, 't3', 3)", (THREAD,))
            self.history.commit()
            second = probe.codex_context(databases, THREAD)
        self.assertEqual(first["latest_turn"], second["latest_turn"])
        self.assertEqual(second["latest_turn"]["started_at_ms"], 200_000)
        with probe.codex_databases(self.home) as databases:
            later = probe.codex_context(databases, THREAD)
        self.assertEqual(later["latest_turn"]["started_at_ms"], 300_000)

    def test_a_database_larger_than_a_copy_takes_is_not_read(self) -> None:
        before = folder(self.home)
        with mock.patch.object(probe, "COPY_LIMIT", 4096):
            threads = threads_of(self.home)
        self.assertEqual(folder(self.home), before)
        self.assertEqual(threads["rows"], [])
        self.assertIn("limit", threads["error"])


class ProbeCopiesOneMoment(unittest.TestCase):
    """A part that appears, goes or is replaced while the probe copies drops
    the copy, as a change of its bytes does."""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.home = Path(self.tmp.name) / "codex-home"
        self.home.mkdir()
        self.db = self.home / "state_5.sqlite"
        conn = sqlite3.connect(self.db)
        conn.execute("PRAGMA journal_mode=WAL")
        conn.execute(THREADS)
        conn.execute("INSERT INTO threads VALUES (?, 1, 'old-model', '', 'paged', '0.0.1')", (THREAD,))
        conn.commit()
        conn.close()
        self.writer = None

    def tearDown(self) -> None:
        if self.writer:
            self.writer.close()
        self.tmp.cleanup()

    def copying(self, during):
        """Runs `during` once, after the probe's first copy of the database."""
        real, calls = probe.pieces, []

        def pieces(f, limit):
            yield from real(f, limit)
            calls.append(f)
            if len(calls) == 1:
                during()
        return mock.patch.object(probe, "pieces", pieces), calls

    def test_a_wal_that_appears_during_the_copy_drops_it(self) -> None:
        self.assertFalse(Path(f"{self.db}-wal").exists())

        def commit() -> None:
            # A provider opens the closed database and commits to a new -wal.
            self.writer = sqlite3.connect(self.db)
            self.writer.execute("PRAGMA wal_autocheckpoint=0")
            self.writer.execute("UPDATE threads SET model='new-model'")
            self.writer.commit()
        patch, _ = self.copying(commit)
        with patch:
            threads = threads_of(self.home)
        self.assertIsNone(threads["error"])
        self.assertEqual([row["model"] for row in threads["rows"]], ["new-model"])

    def test_a_wal_replaced_by_another_file_drops_the_copy(self) -> None:
        self.writer = sqlite3.connect(self.db)
        self.writer.execute("PRAGMA wal_autocheckpoint=0")
        self.writer.execute("UPDATE threads SET model='new-model'")
        self.writer.commit()
        wal = Path(f"{self.db}-wal")
        stopped = Path(self.tmp.name) / "stopped"
        stopped.mkdir()
        for suffix in ("", "-wal"):
            Path(f"{stopped / self.db.name}{suffix}").write_bytes(Path(f"{self.db}{suffix}").read_bytes())
        self.writer.close()
        self.writer = None
        self.home = stopped
        wal = Path(f"{stopped / self.db.name}-wal")

        def replace() -> None:
            # The same bytes under the same name, in another file.
            data = wal.read_bytes()
            wal.rename(stopped / "aside")
            wal.write_bytes(data)
        patch, calls = self.copying(replace)
        with patch:
            threads = threads_of(self.home)
        self.assertIsNone(threads["error"])
        self.assertEqual([row["model"] for row in threads["rows"]], ["new-model"])
        # The first copy and its check, then a whole second copy.
        self.assertGreater(len(calls), 4)

    def test_a_database_changed_and_changed_back_during_the_copy_drops_it(self) -> None:
        # A provider that keeps its connection and empties its -wal after
        # each commit, each step more than a step of the file clock apart.
        self.writer = sqlite3.connect(self.db)
        self.writer.execute("PRAGMA wal_autocheckpoint=0")

        def commit(updated_at: int) -> None:
            time.sleep(0.05)
            self.writer.execute("UPDATE threads SET updated_at=?", (updated_at,))
            self.writer.commit()
            self.writer.execute("PRAGMA wal_checkpoint(TRUNCATE)")

        commit(10)
        before = self.db.read_bytes()
        patch, calls = self.copying(lambda: (commit(11), commit(10)))
        with patch:
            threads = threads_of(self.home)
        self.assertEqual(self.db.read_bytes(), before, "the same bytes back")
        self.assertIsNone(threads["error"])
        self.assertEqual([row["updated_at"] for row in threads["rows"]], [10])
        # The first copy and its check, then a whole second copy.
        self.assertGreater(len(calls), 4)


class ProbeReadsOnlyWal(unittest.TestCase):
    def test_a_database_with_a_rollback_journal_is_not_read(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "codex-home"
            home.mkdir()
            conn = sqlite3.connect(home / "state_5.sqlite", isolation_level=None)
            try:
                conn.execute(THREADS)
                conn.execute("INSERT INTO threads VALUES (?, 1, 'committed-model', '', 'paged', '0.0.1')",
                             (THREAD,))
                # A transaction under way has written pages into the database
                # file, which a rollback restores from the journal.
                conn.execute("PRAGMA cache_size=2")
                conn.execute("BEGIN IMMEDIATE")
                conn.execute("UPDATE threads SET model='rolled-back-model'")
                conn.execute("CREATE TABLE pad (x)")
                conn.executemany("INSERT INTO pad VALUES (zeroblob(4000))", [()] * 200)
                self.assertTrue((home / "state_5.sqlite-journal").exists())
                for phase in ("during a transaction", "at rest"):
                    before = folder(home)
                    threads = threads_of(home)
                    self.assertEqual(folder(home), before, phase)
                    self.assertEqual(threads["rows"], [], phase)
                    self.assertIn("mode", threads["error"], phase)
                    if phase.startswith("during"):
                        conn.execute("ROLLBACK")
            finally:
                conn.close()

    def test_a_journal_beside_a_database_in_wal_mode_is_not_read(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp) / "codex-home"
            home.mkdir()
            conn = sqlite3.connect(home / "state_5.sqlite")
            conn.execute("PRAGMA journal_mode=WAL")
            conn.execute(THREADS)
            conn.commit()
            conn.close()
            (home / "state_5.sqlite-journal").write_bytes(b"\x01" * 512)
            threads = threads_of(home)
            self.assertEqual(threads["rows"], [])
            self.assertIn("mode", threads["error"])


if __name__ == "__main__":
    unittest.main()
