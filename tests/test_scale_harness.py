#!/usr/bin/env python3
"""Unit tests for benchmarks/grid/scale_harness.py (`SCALE-1`)."""

from __future__ import annotations

import json
import os
import platform
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock


REPO_ROOT = Path(__file__).resolve().parents[1]
HARNESS_DIR = REPO_ROOT / "benchmarks" / "grid"
if str(HARNESS_DIR) not in sys.path:
    sys.path.insert(0, str(HARNESS_DIR))

import scale_harness  # noqa: E402


class ScaleHarnessTests(unittest.TestCase):
    def test_sanitized_host_info_has_no_identifiers_or_paths(self) -> None:
        host = scale_harness.collect_sanitized_host_info()
        serialized = json.dumps(host).lower()
        hostname = platform.node().strip().lower()
        if hostname:
            self.assertNotIn(hostname, serialized)
        for env_key in ("USERNAME", "USER", "LOGNAME"):
            user = (os.environ.get(env_key) or "").strip().lower()
            if len(user) >= 3:
                self.assertNotIn(user, serialized)
        for val in host.values():
            if isinstance(val, str):
                self.assertNotIn("\\", val)
                self.assertNotIn("/", val)

    def test_aggregate_median_min_and_max(self) -> None:
        runs = [
            {
                "config": {"workers": 100, "quick": False},
                "burst": {"wall_ms": 1000.0, "tasks": 200, "failed": 0},
                "flag": True,
            },
            {
                "config": {"workers": 100, "quick": False},
                "burst": {"wall_ms": 1500.0, "tasks": 220, "failed": 0},
                "flag": True,
            },
            {
                "config": {"workers": 100, "quick": False},
                "burst": {"wall_ms": 2000.0, "tasks": 240, "failed": 0},
                "flag": True,
            },
        ]
        med = scale_harness.aggregate_median(runs)
        lo = scale_harness.aggregate_extremum(runs, min)
        hi = scale_harness.aggregate_extremum(runs, max)

        self.assertEqual(med["config"], {"workers": 100, "quick": False})
        self.assertIs(med["flag"], True)
        self.assertEqual(med["burst"]["wall_ms"], 1500.0)
        self.assertEqual(med["burst"]["tasks"], 220)
        self.assertEqual(lo["burst"]["wall_ms"], 1000.0)
        self.assertEqual(lo["burst"]["tasks"], 200)
        self.assertEqual(hi["burst"]["wall_ms"], 2000.0)
        self.assertEqual(hi["burst"]["tasks"], 240)

    def test_network_info_summary_and_output_paths(self) -> None:
        cfg = {"workers": 500, "base_latency_ms": 0, "jitter_ms": 0, "loss_prob": 0.0}
        self.assertEqual(
            scale_harness.network_info(cfg),
            {
                "mode": "loopback (127.0.0.1), master subprocess and in-process simulated workers on one host",
                "base_latency_ms": 0,
                "jitter_ms": 0,
                "loss_prob": 0.0,
            },
        )

        host = {"os": "Windows", "arch": "AMD64"}
        loop_path = scale_harness.default_result_path(HARNESS_DIR / "results", "2026-11-14", host, cfg)
        self.assertEqual(loop_path.name, "2026-11-14-scale1-windows-amd64-500w.json")

        imp_cfg = {"workers": 100, "base_latency_ms": 25, "jitter_ms": 10, "loss_prob": 0.01}
        imp_path = scale_harness.default_result_path(HARNESS_DIR / "results", "2026-11-14", host, imp_cfg)
        self.assertEqual(imp_path.name, "2026-11-14-scale1-windows-amd64-100w-imp-25ms-10ms.json")

        lines = scale_harness.format_summary_lines({"config": cfg})
        self.assertTrue(any("SCALE-1 Summary" in line for line in lines))
        self.assertTrue(any("workers=500" in line for line in lines))

    def test_python_files_have_pure_lf_endings(self) -> None:
        for path in (
            HARNESS_DIR / "scale_harness.py",
            REPO_ROOT / "tests" / "test_scale_harness.py",
        ):
            self.assertNotIn(b"\r\n", path.read_bytes(), f"CRLF detected in {path}")


class Bug152HardeningTests(unittest.TestCase):
    def test_build_isolated_env_sets_oxideswarm_home_and_no_color(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            with mock.patch.dict(
                os.environ,
                {"OXIDESWARM_SECRET": "leak", "RUSTY_GRID_CONFIG": "/bad"},
                clear=False,
            ):
                env = scale_harness.build_isolated_env(root)
            self.assertNotIn("OXIDESWARM_SECRET", env)
            self.assertNotIn("RUSTY_GRID_CONFIG", env)
            self.assertEqual(env["OXIDESWARM_HOME"], str(root / "home" / ".oxideswarm"))
            self.assertEqual(env["NO_COLOR"], "1")

    def test_main_rejects_invalid_numeric_bounds_before_running(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fake_bin = Path(td) / "oxideswarm"
            fake_drv = Path(td) / "scale_load_driver"
            fake_bin.write_bytes(b"bin")
            fake_drv.write_bytes(b"drv")
            base = ["--bin", str(fake_bin), "--driver", str(fake_drv), "--no-write"]

            bad_cases = [
                ["--workers", "0"],
                ["--submitters", "0"],
                ["--tasks", "0"],
                ["--base-latency-ms", "-1"],
                ["--jitter-ms", "-1"],
                ["--loss-prob", "-0.1"],
                ["--loss-prob", "1.5"],
                ["--loss-prob", "nan"],
                ["--timeout", "0"],
            ]
            with mock.patch.object(
                scale_harness,
                "run_once",
                side_effect=AssertionError("run_once must not be called for invalid args"),
            ):
                for extra in bad_cases:
                    rc = scale_harness.main(base + extra)
                    self.assertEqual(rc, 2, f"expected rc=2 for {extra}, got {rc}")

    def test_darwin_sysctl_and_run_once_enforce_timeouts(self) -> None:
        seen_timeouts: list[object] = []

        def fake_check_output(cmd, **kw):
            seen_timeouts.append((cmd, kw.get("timeout")))
            if "hw.memsize" in cmd:
                return "17179869184\n"
            return "Apple M3\n"

        with mock.patch.object(scale_harness.platform, "system", return_value="Darwin"), \
             mock.patch.object(scale_harness.subprocess, "check_output", side_effect=fake_check_output):
            self.assertEqual(scale_harness.detect_cpu_model(), "Apple M3")
            self.assertEqual(scale_harness.detect_ram_gb(), 16.0)
        self.assertEqual(len(seen_timeouts), 2)
        for _cmd, t in seen_timeouts:
            self.assertIsNotNone(t)
            self.assertGreater(t, 0)

        args = scale_harness.parse_args(["--quick", "--timeout", "123"])
        fake_res = mock.MagicMock(returncode=0, stdout='{"ok": true}', stderr="")
        with mock.patch.object(scale_harness.subprocess, "run", return_value=fake_res) as run_mock:
            out = scale_harness.run_once(args, 1)
        self.assertEqual(out, {"ok": True})
        self.assertEqual(run_mock.call_args.kwargs.get("timeout"), 123)

    def test_write_result_atomic_valid_nested_and_rejects_bad_targets(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            target = Path(td) / "nested" / "scale" / "report.json"
            scale_harness.write_result_atomic(target, b'{"v": 1}\n')
            self.assertEqual(target.read_bytes(), b'{"v": 1}\n')

            scale_harness.write_result_atomic(target, b'{"v": 2}\n')
            self.assertEqual(target.read_bytes(), b'{"v": 2}\n')
            leftovers = [p.name for p in target.parent.iterdir() if ".tmp." in p.name]
            self.assertEqual(leftovers, [])

            for bad in ("", "   ", os.path.join(td, "d") + os.sep, td + "/"):
                with self.assertRaises(ValueError):
                    scale_harness.write_result_atomic(bad, b"{}\n")

            existing_dir = Path(td) / "existing_dir"
            existing_dir.mkdir(exist_ok=True)
            with self.assertRaises(ValueError):
                scale_harness.write_result_atomic(existing_dir, b"{}\n")

            if os.name == "nt":
                real_dir = Path(td) / "real_dir"
                real_dir.mkdir(exist_ok=True)
                junc = Path(td) / "junc_dir"
                res = subprocess.run(
                    ["cmd", "/c", "mklink", "/J", str(junc), str(real_dir)],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
                try:
                    with self.assertRaises(ValueError):
                        scale_harness.write_result_atomic(junc, b"{}\n")
                    with self.assertRaises(ValueError):
                        scale_harness.write_result_atomic(junc / "out.json", b"{}\n")
                    with self.assertRaises(ValueError):
                        scale_harness.write_result_atomic(junc / "sub" / "out.json", b"{}\n")
                finally:
                    subprocess.run(["cmd", "/c", "rmdir", str(junc)], capture_output=True)
            else:
                real_file = Path(td) / "real.json"
                real_file.write_bytes(b"orig\n")
                link_file = Path(td) / "link.json"
                os.symlink(real_file, link_file)
                with self.assertRaises(ValueError):
                    scale_harness.write_result_atomic(link_file, b"new\n")

                real_dir = Path(td) / "real_dir"
                real_dir.mkdir(exist_ok=True)
                link_dir = Path(td) / "link_dir"
                os.symlink(real_dir, link_dir)
                with self.assertRaises(ValueError):
                    scale_harness.write_result_atomic(link_dir / "out.json", b"{}\n")
                with self.assertRaises(ValueError):
                    scale_harness.write_result_atomic(link_dir / "sub" / "out.json", b"{}\n")

                if hasattr(os, "mkfifo"):
                    fifo = Path(td) / "out.fifo"
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        scale_harness.write_result_atomic(fifo, b"{}\n")


if __name__ == "__main__":
    unittest.main()
