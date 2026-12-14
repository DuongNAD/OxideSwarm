#!/usr/bin/env python3
"""Tests for scripts/ci_heartbeat.py (TEST-29, BUG-140; stdlib only)."""
import importlib.util
import io
import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, ".."))
SCRIPT_PATH = os.path.join(ROOT, "scripts", "ci_heartbeat.py")


def load_ci_heartbeat():
    spec = importlib.util.spec_from_file_location("ci_heartbeat", SCRIPT_PATH)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {SCRIPT_PATH}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class CiHeartbeatTests(unittest.TestCase):
    def _run_main(self, argv):
        mod = load_ci_heartbeat()
        out_buf = io.BytesIO()
        err_buf = io.StringIO()

        class FakeStdout:
            def __init__(self, buf):
                self.buffer = buf

        with mock.patch.object(sys, "stdout", FakeStdout(out_buf)), mock.patch.object(sys, "stderr", err_buf):
            try:
                rc = mod.main(argv)
            except SystemExit as exc:
                rc = exc.code if isinstance(exc.code, int) else 2
        return rc, out_buf.getvalue().decode("utf-8", "replace"), err_buf.getvalue()

    def test_passthrough_output_log_and_exit_code(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "nested", "run.log")
            rc, out, _ = self._run_main(
                [
                    "--log",
                    log_path,
                    "--interval",
                    "5",
                    "--",
                    sys.executable,
                    "-c",
                    "import sys; print('hello-out'); print('hello-err', file=sys.stderr); sys.exit(7)",
                ]
            )
            self.assertEqual(rc, 7)
            self.assertIn("hello-out", out)
            self.assertIn("hello-err", out)
            with open(log_path, encoding="utf-8") as fh:
                logged = fh.read()
            self.assertIn("hello-out", logged)
            self.assertIn("hello-err", logged)

            # Missing executable returns 127 cleanly.
            rc_missing, _, err_missing = self._run_main(
                ["--log", os.path.join(tmp, "miss.log"), "--", "definitely_not_a_real_ox_binary_xyz"]
            )
            self.assertEqual(rc_missing, 127)
            self.assertIn("cannot start", err_missing)

    def test_heartbeat_emits_while_running_and_joins_before_return(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "beat.log")
            rc, out, _ = self._run_main(
                [
                    "--log",
                    log_path,
                    "--interval",
                    "0.08",
                    "--",
                    sys.executable,
                    "-c",
                    "import time; print('step-one', flush=True); time.sleep(0.28); print('step-two', flush=True)",
                ]
            )
            self.assertEqual(rc, 0)
            self.assertIn("[heartbeat ", out)
            self.assertIn("last output line: step-one", out)
            self.assertIn("step-two", out)
            with open(log_path, encoding="utf-8") as fh:
                logged = fh.read()
            self.assertIn("step-one", logged)
            self.assertIn("step-two", logged)

    def test_rejects_non_positive_or_non_finite_interval(self):
        with tempfile.TemporaryDirectory() as tmp:
            log_path = os.path.join(tmp, "bad_interval.log")
            marker = os.path.join(tmp, "should_not_exist")
            for bad in ("0", "-1", "nan", "inf", "-inf"):
                rc, _, err = self._run_main(
                    [
                        "--log",
                        log_path,
                        "--interval",
                        bad,
                        "--",
                        sys.executable,
                        "-c",
                        f"open({marker!r}, 'w').write('ran')",
                    ]
                )
                self.assertEqual(rc, 2, f"expected exit 2 for --interval {bad!r}, got {rc}, err={err!r}")
                self.assertIn("interval", err.lower())
                self.assertFalse(os.path.exists(marker), f"child should not run for --interval {bad!r}")

    def test_rejects_trailing_sep_directory_and_links_as_log_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            existing_dir = os.path.join(tmp, "adir")
            os.makedirs(existing_dir)
            for bad_log in (existing_dir, os.path.join(tmp, "trail.log") + os.sep):
                rc, _, err = self._run_main(
                    ["--log", bad_log, "--", sys.executable, "-c", "print('x')"]
                )
                self.assertEqual(rc, 2, f"expected exit 2 for {bad_log!r}, got {rc}, err={err!r}")

            if os.name == "nt":
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                junc = os.path.join(tmp, "junc_dir")
                res = subprocess.run(
                    ["cmd.exe", "/C", "mklink", "/J", junc, outside],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                for bad_log in (
                    os.path.join(junc, "run.log"),
                    os.path.join(junc, "nested", "run.log"),
                ):
                    rc, _, err = self._run_main(
                        ["--log", bad_log, "--", sys.executable, "-c", "print('x')"]
                    )
                    self.assertEqual(rc, 2, f"expected exit 2 for {bad_log!r}, got {rc}, err={err!r}")
                self.assertFalse(os.path.exists(os.path.join(outside, "run.log")))
                self.assertFalse(os.path.exists(os.path.join(outside, "nested")))
            else:
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                sentinel = os.path.join(outside, "sentinel.txt")
                with open(sentinel, "w", encoding="utf-8") as fh:
                    fh.write("keep")
                sym_file = os.path.join(tmp, "sym.log")
                os.symlink(sentinel, sym_file)
                rc, _, err = self._run_main(
                    ["--log", sym_file, "--", sys.executable, "-c", "print('x')"]
                )
                self.assertEqual(rc, 2, f"expected exit 2 for symlink log, got {rc}, err={err!r}")
                with open(sentinel, encoding="utf-8") as fh:
                    self.assertEqual(fh.read(), "keep")

                sym_dir = os.path.join(tmp, "sym_dir")
                os.symlink(outside, sym_dir)
                for bad_log in (
                    os.path.join(sym_dir, "run.log"),
                    os.path.join(sym_dir, "nested", "run.log"),
                ):
                    rc, _, err = self._run_main(
                        ["--log", bad_log, "--", sys.executable, "-c", "print('x')"]
                    )
                    self.assertEqual(rc, 2, f"expected exit 2 for {bad_log!r}, got {rc}, err={err!r}")
                self.assertFalse(os.path.exists(os.path.join(outside, "run.log")))
                self.assertFalse(os.path.exists(os.path.join(outside, "nested")))

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(tmp, "out.fifo")
                    os.mkfifo(fifo)
                    rc, _, err = self._run_main(
                        ["--log", fifo, "--", sys.executable, "-c", "print('x')"]
                    )
                    self.assertEqual(rc, 2, f"expected exit 2 for fifo log, got {rc}, err={err!r}")


if __name__ == "__main__":
    unittest.main()
