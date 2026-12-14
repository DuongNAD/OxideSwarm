#!/usr/bin/env python3
"""Unit tests for endurance.py FD closure, bounded log/ticket reads, and atomic no-follow I/O (BUG-158).

Kept in a dedicated test file (separate from tests/test_endurance_harness.py) for zero overlap.
Standard library only; no network, no binary required.
"""

from __future__ import annotations

import gc
import importlib.util
import os
import stat
import subprocess
import sys
import tempfile
import unittest
import warnings
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, ".."))
ENDURANCE_DIR = os.path.join(REPO, "benchmarks", "endurance")
if ENDURANCE_DIR not in sys.path:
    sys.path.insert(0, ENDURANCE_DIR)
SCRIPT = os.path.join(ENDURANCE_DIR, "endurance.py")
spec = importlib.util.spec_from_file_location("endurance", SCRIPT)
endurance = importlib.util.module_from_spec(spec)
spec.loader.exec_module(endurance)


class Bug158EnduranceIoGuardTests(unittest.TestCase):
    def test_endurance_and_soak_spawn_close_parent_log_fd_immediately_and_on_error(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cluster = endurance.EnduranceCluster(sys.executable, td, workers=1)
            fake_proc = mock.MagicMock()
            fake_proc.pid = 424242
            fake_proc.poll.return_value = 0

            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                with mock.patch.object(endurance.subprocess, "Popen", return_value=fake_proc):
                    cluster._spawn("master", ["--version"])
                self.assertEqual(len(cluster.procs), 1)
                self.assertIsNone(cluster.procs[0][2])
                os.unlink(os.path.join(td, "master.log"))

                with mock.patch.object(endurance.subprocess, "Popen", side_effect=OSError("spawn failed")):
                    with self.assertRaises(OSError):
                        cluster._spawn("broken", ["--version"])
                os.unlink(os.path.join(td, "broken.log"))
                cluster.stop()

                soak_dir = os.path.join(td, "soak")
                os.makedirs(soak_dir, exist_ok=True)
                soak = endurance.SoakCluster(sys.executable, soak_dir, workers=1)
                with mock.patch.object(endurance.subprocess, "Popen", return_value=fake_proc), \
                     mock.patch.object(soak, "_record_pid_start", return_value=None):
                    p, log = soak._spawn_role_proc("worker0-1", "worker0", ["--version"])
                self.assertIs(p, fake_proc)
                self.assertIsNone(log)
                os.unlink(os.path.join(soak_dir, "worker0-1.log"))

                with mock.patch.object(endurance.subprocess, "Popen", side_effect=OSError("boom")):
                    with self.assertRaises(OSError):
                        soak._spawn_role_proc("err-1", "worker0", ["--version"])
                os.unlink(os.path.join(soak_dir, "err-1.log"))
                gc.collect()

            resource_warnings = [w for w in caught if issubclass(w.category, ResourceWarning)]
            self.assertEqual(resource_warnings, [])

    def test_write_text_atomic_and_write_record_reject_links_dirs_and_fifo(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "nested", "out", "rec.json")
            endurance.write_text_atomic(target, '{"ok": 1}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"ok": 1}\n')
            endurance.write_text_atomic(target, '{"ok": 2}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"ok": 2}\n')
            leftovers = [n for n in os.listdir(os.path.dirname(target)) if ".tmp." in n]
            self.assertEqual(leftovers, [])

            for bad in ("", "   ", os.path.join(td, "d") + os.sep, td + "/"):
                with self.assertRaises(ValueError):
                    endurance.write_text_atomic(bad, "{}\n")

            existing_dir = os.path.join(td, "existing_dir")
            os.makedirs(existing_dir, exist_ok=True)
            with self.assertRaises(ValueError):
                endurance.write_text_atomic(existing_dir, "{}\n")

            if os.name == "nt":
                real_dir = os.path.join(td, "real_dir")
                os.makedirs(real_dir, exist_ok=True)
                junc = os.path.join(td, "junc_dir")
                res = subprocess.run(
                    ["cmd", "/c", "mklink", "/J", junc, real_dir],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
                try:
                    with self.assertRaises(ValueError):
                        endurance.write_text_atomic(junc, "{}\n")
                    with self.assertRaises(ValueError):
                        endurance.write_text_atomic(os.path.join(junc, "rec.json"), "{}\n")
                    with self.assertRaises(ValueError):
                        endurance.write_text_atomic(os.path.join(junc, "sub", "rec.json"), "{}\n")
                finally:
                    subprocess.run(["cmd", "/c", "rmdir", junc], capture_output=True)
            else:
                real_file = os.path.join(td, "real.json")
                with open(real_file, "w", encoding="utf-8") as f:
                    f.write("orig\n")
                link_file = os.path.join(td, "link.json")
                os.symlink(real_file, link_file)
                with self.assertRaises(ValueError):
                    endurance.write_text_atomic(link_file, "new\n")

                real_dir = os.path.join(td, "real_dir")
                os.makedirs(real_dir, exist_ok=True)
                link_dir = os.path.join(td, "link_dir")
                os.symlink(real_dir, link_dir)
                with self.assertRaises(ValueError):
                    endurance.write_text_atomic(os.path.join(link_dir, "rec.json"), "{}\n")
                with self.assertRaises(ValueError):
                    endurance.write_text_atomic(os.path.join(link_dir, "sub", "rec.json"), "{}\n")

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "rec.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        endurance.write_text_atomic(fifo, "{}\n")

    def test_read_log_seeks_bounded_and_refuses_links(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            cluster = endurance.EnduranceCluster(sys.executable, td, workers=1)
            log_path = os.path.join(td, "master.log")
            with open(log_path, "wb") as f:
                f.write(b"A" * 8192)
                f.write(b"TAIL_MARKER_BUG158\n")

            with mock.patch.object(endurance, "MAX_LOG_READ_BYTES", 256):
                tail = cluster.read_log("master")
            self.assertIn("TAIL_MARKER_BUG158", tail)
            self.assertLessEqual(len(tail), 256)

            if os.name == "nt":
                fake_lstat = os.stat_result((stat.S_IFLNK | 0o777, 0, 0, 1, 0, 0, 0, 0, 0, 0))
                with mock.patch.object(endurance.os, "lstat", return_value=fake_lstat):
                    self.assertEqual(cluster.read_log("master"), "")
            else:
                link_log = os.path.join(td, "worker0.log")
                os.symlink(log_path, link_log)
                self.assertEqual(cluster.read_log("worker0"), "")

    def test_resolve_master_arg_refuses_links_non_regular_and_oversized(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ticket = os.path.join(td, "ticket.txt")
            with open(ticket, "w", encoding="utf-8") as f:
                f.write("127.0.0.1:9000\n")
            self.assertEqual(endurance.resolve_master_arg("@" + ticket), "127.0.0.1:9000")

            big = os.path.join(td, "big.txt")
            with open(big, "wb") as f:
                f.write(b"B" * 256)
            with mock.patch.object(endurance, "MAX_MASTER_TICKET_BYTES", 64):
                with self.assertRaises(ValueError):
                    endurance.resolve_master_arg("@" + big)

            if os.name == "nt":
                fake_lstat = os.stat_result((stat.S_IFLNK | 0o777, 0, 0, 1, 0, 0, 0, 0, 0, 0))
                with mock.patch.object(endurance.os, "lstat", return_value=fake_lstat):
                    with self.assertRaises(ValueError):
                        endurance.resolve_master_arg("@" + ticket)
            else:
                link = os.path.join(td, "link.txt")
                os.symlink(ticket, link)
                with self.assertRaises(ValueError):
                    endurance.resolve_master_arg("@" + link)

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "ticket.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        endurance.resolve_master_arg("@" + fifo)


if __name__ == "__main__":
    unittest.main()
