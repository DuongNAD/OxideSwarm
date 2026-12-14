#!/usr/bin/env python3
"""Unit tests for benchmarks/model-bringup/laya_session1.py (BUG-160).

Standard library only; no network, no laya/PyTorch install required.
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import stat
import subprocess
import tempfile
import unittest
from contextlib import redirect_stderr
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, ".."))
SCRIPT = os.path.join(REPO, "benchmarks", "model-bringup", "laya_session1.py")
spec = importlib.util.spec_from_file_location("laya_session1", SCRIPT)
laya = importlib.util.module_from_spec(spec)
spec.loader.exec_module(laya)


class Bug160LayaSession1Tests(unittest.TestCase):
    def test_write_json_atomic_valid_nested_utf8_and_rejects_bad_targets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "nested", "res", "out.json")
            laya.write_json_atomic(target, {"text": "Mở cài đặt"}, ensure_ascii=False, indent=2)
            with open(target, "r", encoding="utf-8") as f:
                raw = f.read()
            self.assertIn("Mở cài đặt", raw)
            self.assertEqual(json.loads(raw), {"text": "Mở cài đặt"})
            leftovers = [n for n in os.listdir(os.path.dirname(target)) if ".tmp." in n]
            self.assertEqual(leftovers, [])

            for bad in ("", "   ", os.path.join(td, "d") + os.sep, td + "/"):
                with self.assertRaises(ValueError):
                    laya.write_json_atomic(bad, {"ok": 1})

            existing_dir = os.path.join(td, "existing_dir")
            os.makedirs(existing_dir, exist_ok=True)
            with self.assertRaises(ValueError):
                laya.write_json_atomic(existing_dir, {"ok": 1})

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
                        laya.write_json_atomic(junc, {"ok": 1})
                    with self.assertRaises(ValueError):
                        laya.write_json_atomic(os.path.join(junc, "a.json"), {"ok": 1})
                    with self.assertRaises(ValueError):
                        laya.write_json_atomic(os.path.join(junc, "sub", "a.json"), {"ok": 1})
                finally:
                    subprocess.run(["cmd", "/c", "rmdir", junc], capture_output=True)
            else:
                real_file = os.path.join(td, "real.json")
                with open(real_file, "w", encoding="utf-8") as f:
                    f.write("{}\n")
                link_file = os.path.join(td, "link.json")
                os.symlink(real_file, link_file)
                with self.assertRaises(ValueError):
                    laya.write_json_atomic(link_file, {"ok": 1})

                real_dir = os.path.join(td, "real_dir")
                os.makedirs(real_dir, exist_ok=True)
                link_dir = os.path.join(td, "link_dir")
                os.symlink(real_dir, link_dir)
                with self.assertRaises(ValueError):
                    laya.write_json_atomic(os.path.join(link_dir, "a.json"), {"ok": 1})
                with self.assertRaises(ValueError):
                    laya.write_json_atomic(os.path.join(link_dir, "sub", "a.json"), {"ok": 1})

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "a.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        laya.write_json_atomic(fifo, {"ok": 1})

    def test_load_sentences_rejects_non_object_json_oversized_links_and_fifo(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            bad_json = os.path.join(td, "bad.jsonl")
            with open(bad_json, "w", encoding="utf-8") as f:
                f.write("[1, 2, 3]\n")
            with redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as ctx:
                    laya.load_sentences(bad_json)
            self.assertEqual(ctx.exception.code, 2)

            good_json = os.path.join(td, "good.jsonl")
            with open(good_json, "w", encoding="utf-8") as f:
                f.write('{"text": "Mở đèn", "expected": "command"}\n')
            rows = laya.load_sentences(good_json)
            self.assertEqual(len(rows), 1)

            with mock.patch.object(laya, "MAX_SENTENCES_BYTES", 8):
                with redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as ctx:
                        laya.load_sentences(good_json)
                self.assertEqual(ctx.exception.code, 2)

            if os.name == "nt":
                fake_lstat = os.stat_result((stat.S_IFLNK | 0o777, 0, 0, 1, 0, 0, 0, 0, 0, 0))
                with mock.patch.object(laya.os, "lstat", return_value=fake_lstat):
                    with redirect_stderr(io.StringIO()):
                        with self.assertRaises(SystemExit) as ctx:
                            laya.load_sentences(good_json)
                self.assertEqual(ctx.exception.code, 2)
            else:
                link_path = os.path.join(td, "link.jsonl")
                os.symlink(good_json, link_path)
                with redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit) as ctx:
                        laya.load_sentences(link_path)
                self.assertEqual(ctx.exception.code, 2)

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "in.fifo")
                    os.mkfifo(fifo)
                    with redirect_stderr(io.StringIO()):
                        with self.assertRaises(SystemExit) as ctx:
                            laya.load_sentences(fifo)
                    self.assertEqual(ctx.exception.code, 2)

    def test_dir_bytes_counts_regular_files_only(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            f1 = os.path.join(td, "a.bin")
            with open(f1, "wb") as f:
                f.write(b"0123456789")
            if os.name != "nt":
                os.symlink(f1, os.path.join(td, "link.bin"))
                if hasattr(os, "mkfifo"):
                    os.mkfifo(os.path.join(td, "p.fifo"))
            self.assertEqual(laya.dir_bytes(td), 10)

    def test_parse_args_and_spawn_phase_enforce_phase_timeout(self) -> None:
        for bad in ("0", "-5", "nan", "inf"):
            with redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit):
                    laya.parse_args(["--backend", "stub", "--phase-timeout", bad])

        args = laya.parse_args(["--backend", "stub", "--phase-timeout", "42"])
        self.assertEqual(args.phase_timeout, 42.0)

        with tempfile.TemporaryDirectory() as td:
            def fake_run(cmd, **kw):
                rf = cmd[cmd.index("--result-file") + 1]
                with open(rf, "w", encoding="utf-8") as f:
                    json.dump({"import_s": 0.0, "load_s": 0.1}, f)
                return mock.MagicMock(returncode=0)

            with mock.patch.object(laya.subprocess, "run", side_effect=fake_run) as run_mock:
                res = laya.spawn_phase("load", args, {}, td)
            self.assertEqual(run_mock.call_args.kwargs.get("timeout"), 42.0)
            self.assertIn("process_wall_s", res)


if __name__ == "__main__":
    unittest.main()
