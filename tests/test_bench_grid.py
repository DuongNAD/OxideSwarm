#!/usr/bin/env python3
"""
tests/test_bench_grid.py - checks of the pure helpers in benchmarks/grid/bench_grid.py.

No binary, no cluster, no network: percentile maths, the `Inputs:` line parser and the seeded input
tree. The benchmark itself runs with `python3 benchmarks/grid/bench_grid.py --bin <oxideswarm>`.

Run:   python3 tests/test_bench_grid.py
"""

import importlib.util
import os
import json
import socket
import tempfile
import unittest
from unittest import mock
import datetime

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "benchmarks", "grid", "bench_grid.py")
spec = importlib.util.spec_from_file_location("bench_grid", SCRIPT)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class Stats(unittest.TestCase):
    def test_percentile_nearest_rank(self):
        values = list(range(1, 101))
        self.assertEqual(bench.percentile(values, 50), 50)
        self.assertEqual(bench.percentile(values, 99), 99)
        self.assertEqual(bench.percentile(values, 100), 100)
        self.assertEqual(bench.percentile([7], 99), 7)

    def test_percentile_empty_is_an_error(self):
        with self.assertRaises(ValueError):
            bench.percentile([], 50)

    def test_summarize(self):
        s = bench.summarize([3, 1, 2])
        self.assertEqual((s["median"], s["min"], s["max"], s["runs"]), (2, 1, 3, 3))


class Parsing(unittest.TestCase):
    def test_inputs_line(self):
        line = "Inputs: 500 files (15.9 MiB); sent 501 of 501 blobs (16.0 MiB), 0 already on the master\n"
        p = bench.parse_inputs_line("noise\n" + line)
        self.assertEqual((p["files"], p["blobs_sent"], p["blobs_total"]), (500, 501, 501))
        self.assertEqual(p["blobs_already_on_master"], 0)

    def test_missing_line(self):
        self.assertIsNone(bench.parse_inputs_line("nothing here"))

    def test_workspace_line(self):
        line = "Workspace 'bench1c-r1-0a1b2c': 312 files (4.2 MiB); sent 313 of 313 blobs (4.3 MiB), 0 already on the master\n"
        p = bench.parse_workspace_line("info\n" + line)
        self.assertEqual(p["workspace"], "bench1c-r1-0a1b2c")
        self.assertEqual((p["files"], p["blobs_sent"], p["blobs_total"]), (312, 313, 313))
        self.assertEqual(p["blobs_already_on_master"], 0)
        self.assertIsNone(bench.parse_workspace_line("no workspace line"))

    def test_execution_time_ms(self):
        out = "Task 123 completed successfully.\nExit Code: 0\nExecution Time: 1420ms\n"
        self.assertEqual(bench.parse_execution_time_ms(out), 1420)
        self.assertIsNone(bench.parse_execution_time_ms("Exit Code: 0\n"))

    def test_summarize_c_runs(self):
        runs = [
            {
                "cold": {"wall_s": 18.0, "worker_execution_time_ms": 15000, "blobs_sent": 300, "blobs_total": 300, "reused_target": False},
                "warm": {"wall_s": 1.2, "worker_execution_time_ms": 900, "blobs_sent": 0, "blobs_total": 300, "reused_target": True},
            },
            {
                "cold": {"wall_s": 16.0, "worker_execution_time_ms": 14000, "blobs_sent": 300, "blobs_total": 300, "reused_target": False},
                "warm": {"wall_s": 1.0, "worker_execution_time_ms": 800, "blobs_sent": 0, "blobs_total": 300, "reused_target": True},
            },
        ]
        s = bench.summarize_c_runs(runs)
        self.assertEqual(s["cold"]["wall_s"]["median"], 17.0)
        self.assertEqual(s["warm"]["blobs_sent"]["median"], 0)
        self.assertTrue(s["warm"]["all_reused_target"])


class Tree(unittest.TestCase):
    def test_tree_is_deterministic(self):
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
            ta = bench.make_tree(os.path.join(a, "t"), 12, 5, 300)
            tb = bench.make_tree(os.path.join(b, "t"), 12, 5, 300)
            self.assertEqual(ta, tb)
            self.assertEqual(bench.dir_bytes(os.path.join(a, "t")), ta)
            with open(os.path.join(a, "t", "d01", "f0001.bin"), "rb") as f:
                fa = f.read()
            with open(os.path.join(b, "t", "d01", "f0001.bin"), "rb") as f:
                fb = f.read()
            self.assertEqual(fa, fb)


class NoHostname(unittest.TestCase):
    SENTINEL = "SENTINEL-HOST-zq9"

    def test_environment_record_and_file_name_carry_no_host(self):
        with mock.patch.object(socket, "gethostname", return_value=self.SENTINEL), \
             mock.patch.object(bench.platform, "node", return_value=self.SENTINEL):
            hw, osf = bench.hardware(), bench.os_info()
            with tempfile.TemporaryDirectory() as d:
                path = bench.result_path(d, datetime.datetime(2026, 11, 8), osf, hw)
        blob = json.dumps({"hardware": hw, "os": osf, "git": bench.git_info(), "power": bench.power_state()})
        self.assertNotIn(self.SENTINEL, blob)
        self.assertNotIn(self.SENTINEL, path)

    def test_sanitize_worker_caps_strips_host_name_and_id(self):
        raw_worker = {
            "name": self.SENTINEL,
            "cpu_cores": 16,
            "ram_mb": 32768,
            "has_gpu": True,
            "is_simulated_gpu": False,
            "link": "direct",
            "tags": [
                "os:windows",
                "arch:x86_64",
                "id:11111111-2222-3333-4444-555555555555",
                "iso:fs",
                "tool:cargo",
                "tool:rustc",
                "feat:workspaces",
            ],
        }
        cleaned = bench.sanitize_worker_caps(raw_worker)
        dumped = json.dumps(cleaned)
        self.assertNotIn(self.SENTINEL, dumped)
        self.assertNotIn("11111111-2222-3333-4444-555555555555", dumped)
        self.assertEqual(cleaned["os"], "windows")
        self.assertEqual(cleaned["arch"], "x86_64")
        self.assertEqual(cleaned["link"], "direct")
        self.assertEqual(cleaned["isolation"], "fs")
        self.assertEqual(cleaned["tools"], ["cargo", "rustc"])
        self.assertEqual(cleaned["features"], ["workspaces"])

    def test_file_name_shape_and_suffix(self):
        hw, osf = {"cpu_model": "Apple M5"}, {"system": "Darwin", "machine": "arm64"}
        with tempfile.TemporaryDirectory() as d:
            p1 = bench.result_path(d, datetime.datetime(2026, 11, 8), osf, hw)
            self.assertEqual(os.path.basename(p1), "2026-11-08-macos-arm64-apple-m5.json")
            open(p1, "w").close()
            p2 = bench.result_path(d, datetime.datetime(2026, 11, 8), osf, hw)
            self.assertEqual(os.path.basename(p2), "2026-11-08-macos-arm64-apple-m5-2.json")


class Bug145HardeningTests(unittest.TestCase):
    def test_cluster_spawn_closes_log_handle_immediately_and_on_popen_error(self):
        import gc
        import shutil
        import subprocess
        import sys
        import warnings

        with tempfile.TemporaryDirectory() as root:
            wd = os.path.join(root, "wd")
            os.makedirs(wd)
            cluster = bench.Cluster(sys.executable, wd, 1)
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                proc = cluster._spawn("probe", ["-c", "print('bench-ok')"])
                proc.wait(timeout=5)
                with mock.patch.object(bench.subprocess, "Popen", side_effect=OSError("spawn fail")):
                    with self.assertRaises(OSError):
                        cluster._spawn("bad", ["-c", "print('x')"])
                cluster.stop()
                gc.collect()
            rwarns = [w for w in caught if issubclass(w.category, ResourceWarning)]
            self.assertEqual(rwarns, [], [str(w.message) for w in rwarns])
            shutil.rmtree(wd)
            self.assertFalse(os.path.exists(wd))

    def test_cluster_env_isolates_temp_and_oxideswarm_home(self):
        with tempfile.TemporaryDirectory() as root:
            cluster = bench.Cluster("fake-bin", root, 1)
            home = os.path.join(root, "home-w0")
            env = cluster._env(home)
            self.assertEqual(env["OXIDESWARM_HOME"], os.path.join(home, ".oxideswarm"))
            self.assertEqual(env["TMPDIR"], root)
            self.assertEqual(env["TEMP"], root)
            self.assertEqual(env["TMP"], root)

    def test_write_result_atomic_and_refuses_dir_trailing_sep_and_links(self):
        import subprocess

        with tempfile.TemporaryDirectory() as tmp:
            ok_out = os.path.join(tmp, "nested", "res.json")
            bench.write_result_atomic(ok_out, '{"ok": true}\n')
            with open(ok_out, "rb") as f:
                self.assertEqual(f.read(), b'{"ok": true}\n')

            adir = os.path.join(tmp, "adir")
            os.makedirs(adir)
            for bad in ("", adir, os.path.join(tmp, "res.json") + os.sep):
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(bad, "{}\n")

            if os.name == "nt":
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                junc = os.path.join(tmp, "junc_out")
                res = subprocess.run(
                    ["cmd.exe", "/C", "mklink", "/J", junc, outside],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                for bad in (
                    os.path.join(junc, "res.json"),
                    os.path.join(junc, "sub", "res.json"),
                ):
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(bad, "{}\n")
                self.assertFalse(os.path.exists(os.path.join(outside, "res.json")))
                self.assertFalse(os.path.exists(os.path.join(outside, "sub")))
            else:
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                sentinel = os.path.join(outside, "sentinel.json")
                with open(sentinel, "w", encoding="utf-8") as f:
                    f.write("keep")
                sym_file = os.path.join(tmp, "sym.json")
                os.symlink(sentinel, sym_file)
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(sym_file, "{}\n")
                with open(sentinel, encoding="utf-8") as f:
                    self.assertEqual(f.read(), "keep")

                sym_dir = os.path.join(tmp, "sym_dir")
                os.symlink(outside, sym_dir)
                for bad in (
                    os.path.join(sym_dir, "res.json"),
                    os.path.join(sym_dir, "sub", "res.json"),
                ):
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(bad, "{}\n")
                self.assertFalse(os.path.exists(os.path.join(outside, "res.json")))
                self.assertFalse(os.path.exists(os.path.join(outside, "sub")))

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(tmp, "res.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(fifo, "{}\n")

    def test_cluster_start_uses_monotonic_deadlines(self):
        import types

        with tempfile.TemporaryDirectory() as root:
            cluster = bench.Cluster("fake-bin", root, 1)
            port_file = os.path.join(root, "master.port")
            with open(port_file, "w", encoding="utf-8") as f:
                f.write("127.0.0.1:18888\n")

            class FakeProc:
                def poll(self):
                    return None

            with (
                mock.patch.object(bench.time, "time", side_effect=AssertionError("time.time must not be used")),
                mock.patch.object(cluster, "_spawn", return_value=FakeProc()),
                mock.patch.object(
                    cluster,
                    "run",
                    return_value=types.SimpleNamespace(returncode=0, stdout='[{"name":"w0"}]'),
                ),
            ):
                cluster.start()
            self.assertEqual(cluster.addr, "127.0.0.1:18888")

    def test_write_result_atomic_allows_symlinked_system_temp_root_but_refuses_nested_links(self):
        import subprocess

        with tempfile.TemporaryDirectory() as tmp:
            real_tmp = os.path.join(tmp, "real_tmp")
            outside = os.path.join(tmp, "outside")
            outside_sub = os.path.join(outside, "existing_sub")
            os.makedirs(real_tmp)
            os.makedirs(outside_sub)

            alias_tmp = os.path.join(tmp, "alias_tmp")
            nested_link = os.path.join(real_tmp, "evil_link")
            untrusted_link = os.path.join(tmp, "untrusted_link")
            links_to_clean = []

            def _make_dir_link(link_path, target_path):
                if os.name == "nt":
                    res = subprocess.run(
                        ["cmd.exe", "/C", "mklink", "/J", link_path, target_path],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
                else:
                    os.symlink(target_path, link_path)
                links_to_clean.append(link_path)

            try:
                _make_dir_link(alias_tmp, real_tmp)
                _make_dir_link(nested_link, outside)
                _make_dir_link(untrusted_link, outside)

                with mock.patch.object(bench.tempfile, "gettempdir", return_value=alias_tmp):
                    direct_out = os.path.join(alias_tmp, "out.json")
                    bench.write_result_atomic(direct_out, '{"direct": true}\n')
                    with open(os.path.join(real_tmp, "out.json"), encoding="utf-8") as f:
                        self.assertEqual(f.read(), '{"direct": true}\n')

                    nested_out = os.path.join(alias_tmp, "nested", "out.json")
                    bench.write_result_atomic(nested_out, '{"nested": true}\n')
                    with open(os.path.join(real_tmp, "nested", "out.json"), encoding="utf-8") as f:
                        self.assertEqual(f.read(), '{"nested": true}\n')

                    for bad in (
                        os.path.join(alias_tmp, "evil_link", "out.json"),
                        os.path.join(alias_tmp, "evil_link", "missing_sub", "out.json"),
                        os.path.join(alias_tmp, "evil_link", "existing_sub", "out.json"),
                        os.path.join(untrusted_link, "out.json"),
                    ):
                        with self.assertRaises(ValueError):
                            bench.write_result_atomic(bad, "{}\n")
                    self.assertFalse(os.path.exists(os.path.join(outside, "out.json")))
                    self.assertFalse(os.path.exists(os.path.join(outside, "missing_sub")))
                    self.assertFalse(os.path.exists(os.path.join(outside_sub, "out.json")))

                    if os.name != "nt":
                        sentinel = os.path.join(outside, "sentinel.json")
                        with open(sentinel, "w", encoding="utf-8") as f:
                            f.write("keep")
                        os.symlink(sentinel, os.path.join(real_tmp, "sym.json"))
                        with self.assertRaises(ValueError):
                            bench.write_result_atomic(os.path.join(alias_tmp, "sym.json"), "{}\n")
            finally:
                if os.name == "nt":
                    for link_path in reversed(links_to_clean):
                        subprocess.run(["cmd.exe", "/C", "rmdir", link_path], capture_output=True)


if __name__ == "__main__":
    unittest.main()
