#!/usr/bin/env python3
"""
benchmarks/grid/test_bench_shard.py - Pure-helper unit tests for bench_shard_r2_m1.py.

No binary, no cluster, no network. Verifies deterministic 1-based shard partitioning,
Spike R2 savings / `< 30%` stop-rule calculation, Measure M1 `<= 0.50` ratio calculation,
`oxideswarm shard --json` parsing, and NoHostname sanitization.

Run:   python3 benchmarks/grid/test_bench_shard.py
"""

import datetime
import gc
import importlib.util
import json
import os
import socket
import subprocess
import sys
import tempfile
import unittest
import warnings
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "bench_shard_r2_m1.py")
spec = importlib.util.spec_from_file_location("bench_shard_r2_m1", SCRIPT)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class ShardMathTests(unittest.TestCase):
    def test_partition_test_names_1based_modulo(self):
        tests = [f"t{i}" for i in range(7)]
        s1 = bench.partition_test_names(tests, 1, 3)
        s2 = bench.partition_test_names(tests, 2, 3)
        s3 = bench.partition_test_names(tests, 3, 3)
        self.assertEqual(s1, ["t0", "t3", "t6"])
        self.assertEqual(s2, ["t1", "t4"])
        self.assertEqual(s3, ["t2", "t5"])
        self.assertEqual(sorted(s1 + s2 + s3), sorted(tests))

    def test_partition_rejects_out_of_range_index(self):
        with self.assertRaises(ValueError):
            bench.partition_test_names(["a"], 0, 3)
        with self.assertRaises(ValueError):
            bench.partition_test_names(["a"], 4, 3)

    def test_r2_stop_rule_thresholds(self):
        # 29.9% savings -> stop rule triggered
        below = bench.compute_r2_metrics(10.0, 7.01)
        self.assertEqual(below["savings_pct"], 29.9)
        self.assertTrue(below["stop_rule_triggered"])

        # 30.0% savings -> stop rule NOT triggered
        exact = bench.compute_r2_metrics(10.0, 7.0)
        self.assertEqual(exact["savings_pct"], 30.0)
        self.assertFalse(exact["stop_rule_triggered"])

    def test_m1_target_thresholds(self):
        met = bench.compute_m1_metrics(10.0, 5.0)
        self.assertEqual(met["ratio_3w_to_1w"], 0.5)
        self.assertTrue(met["target_met"])

        missed = bench.compute_m1_metrics(10.0, 5.01)
        self.assertFalse(missed["target_met"])

    def test_parse_shard_json(self):
        sample = json.dumps({
            "shard": True,
            "status": "completed",
            "total_shards": 3,
            "completed_shards": 3,
            "failed_shards": 0,
            "machines": 3,
            "waited_ms": 1420,
            "task_time_sum_ms": 3890,
        })
        parsed = bench.parse_shard_json(sample)
        self.assertEqual(parsed["completed_shards"], 3)
        self.assertEqual(parsed["machines"], 3)
        self.assertEqual(parsed["waited_ms"], 1420)
        self.assertEqual(parsed["task_time_sum_ms"], 3890)


class NoHostnameTests(unittest.TestCase):
    SENTINEL = "SENTINEL-HOST-ax2"

    def test_environment_record_and_filename_exclude_hostname(self):
        with mock.patch.object(socket, "gethostname", return_value=self.SENTINEL), \
             mock.patch.object(bench.platform, "node", return_value=self.SENTINEL):
            hw = bench.hardware()
            osf = bench.os_info()
            with tempfile.TemporaryDirectory() as d:
                path = bench.result_path(d, datetime.datetime(2026, 11, 22), osf, hw)
        dumped = json.dumps({"hardware": hw, "os": osf, "git": bench.git_info()})
        self.assertNotIn(self.SENTINEL, dumped)
        self.assertNotIn(self.SENTINEL, path)
        self.assertIn("-r2-m1-", os.path.basename(path))

    def test_remote_report_and_privacy_checks(self):
        sample_report = json.dumps({
            "shard": True,
            "status": "completed",
            "total_shards": 3,
            "completed_shards": 3,
            "failed_shards": 0,
            "machines": 3,
            "waited_ms": 2100,
            "task_time_sum_ms": 5900,
            "shards": [
                {
                    "index": 1,
                    "worker_name": "mac-lab-worker",
                    "stdout": 'ok\nAX2_SHARD_SUMMARY {"executed_tests": 100, "idx": 1, "listed_tests": 300, "total": 3}\n',
                },
                {
                    "index": 2,
                    "worker_name": "win-case-lab",
                    "stdout": 'AX2_SHARD_SUMMARY {"executed_tests": 100, "idx": 2, "listed_tests": 300, "total": 3}\n',
                },
                {
                    "index": 3,
                    "worker_name": "linux-docker-lab",
                    "stdout": 'AX2_SHARD_SUMMARY {"executed_tests": 100, "idx": 3, "listed_tests": 300, "total": 3}\n',
                },
            ],
        })
        full = bench.parse_shard_report_full(sample_report)
        self.assertEqual(full["per_worker_shards"], {"linux-docker-lab": 1, "mac-lab-worker": 1, "win-case-lab": 1})
        self.assertEqual(sum(c["executed_tests"] for c in full["cargo_summaries"]), 300)

        bench.assert_no_private_identifiers({"ok": "mac-lab-worker", "count": 3})
        with self.assertRaises(ValueError):
            bench.assert_no_private_identifiers({"ip": "192.168.99.42"})
        with self.assertRaises(ValueError):
            bench.assert_no_private_identifiers({"tok": "oxs1-abcdefgh12345"})


class Bug149HardeningTests(unittest.TestCase):
    def test_cluster_spawn_closes_log_fd_immediately_and_on_popen_error(self):
        with tempfile.TemporaryDirectory() as td:
            fake_bin = os.path.join(td, "fake_bin")
            os.makedirs(fake_bin, exist_ok=True)
            cluster = bench.Cluster(sys.executable, td, 1, fake_bin)

            fake_proc = mock.MagicMock()
            fake_proc.poll.return_value = 0

            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                with mock.patch.object(bench.subprocess, "Popen", return_value=fake_proc):
                    cluster._spawn("master", ["--version"])
                self.assertEqual(len(cluster.procs), 1)
                self.assertIsNone(cluster.procs[0][2])

                with mock.patch.object(
                    bench.subprocess, "Popen", side_effect=OSError("spawn failed")
                ):
                    with self.assertRaises(OSError):
                        cluster._spawn("broken", ["--version"])

                cluster.stop()
                gc.collect()

            resource_warnings = [
                w for w in caught if issubclass(w.category, ResourceWarning)
            ]
            self.assertEqual(resource_warnings, [])

    def test_cluster_and_remote_env_isolate_temp_dirs(self):
        with tempfile.TemporaryDirectory() as td:
            fake_bin = os.path.join(td, "fake_bin")
            os.makedirs(fake_bin, exist_ok=True)
            with mock.patch.dict(
                os.environ,
                {"OXIDESWARM_SECRET": "leak", "OX_SHARD_INDEX": "9"},
                clear=False,
            ):
                cluster = bench.Cluster(sys.executable, td, 1, fake_bin)
                remote = bench.RemoteCluster(sys.executable, td, "127.0.0.1:9000")
            for env in (cluster.env, remote.env):
                self.assertNotIn("OXIDESWARM_SECRET", env)
                self.assertNotIn("OX_SHARD_INDEX", env)
                expected_tmp = os.path.join(env["HOME"], "tmp")
                self.assertTrue(os.path.isdir(expected_tmp))
                for key in ("TMPDIR", "TEMP", "TMP"):
                    self.assertEqual(env[key], expected_tmp)

    def test_cluster_start_uses_monotonic_deadlines_and_bounded_log_tail(self):
        with tempfile.TemporaryDirectory() as td:
            fake_bin = os.path.join(td, "fake_bin")
            os.makedirs(fake_bin, exist_ok=True)
            cluster = bench.Cluster(sys.executable, td, 1, fake_bin)

            fake_master = mock.MagicMock()
            fake_master.poll.return_value = None

            ticks = iter([100.0, 100.5, 131.0])
            with mock.patch.object(cluster, "_spawn", return_value=fake_master), \
                 mock.patch.object(bench.time, "monotonic", side_effect=lambda: next(ticks)), \
                 mock.patch.object(bench.time, "sleep", return_value=None), \
                 mock.patch.object(
                     bench.time,
                     "time",
                     side_effect=AssertionError("wall-clock time.time() used for deadline"),
                 ):
                with self.assertRaises(SystemExit) as ctx:
                    cluster.start()
            self.assertIn("did not publish its port", str(ctx.exception))

            # Verify bounded tail helper reads only the end of a large log.
            big_log = os.path.join(td, "worker0.log")
            with open(big_log, "wb") as f:
                f.write(b"A" * (300 * 1024))
                f.write(b"TAIL_MARKER_BUG149\n")
            tail = bench._read_log_tail(big_log)
            self.assertIn("TAIL_MARKER_BUG149", tail)
            self.assertLessEqual(len(tail), 1000)

    def test_power_state_linux_closes_sysfs_fds(self):
        with tempfile.TemporaryDirectory() as td:
            bat_dir = os.path.join(td, "BAT0")
            os.makedirs(bat_dir, exist_ok=True)
            with open(os.path.join(bat_dir, "status"), "w", encoding="utf-8") as f:
                f.write("Charging\n")

            orig_join = os.path.join

            def fake_join(a, *p):
                if a == "/sys/class/power_supply":
                    return orig_join(td, *p)
                return orig_join(a, *p)

            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                with mock.patch.object(bench.platform, "system", return_value="Linux"), \
                     mock.patch.object(bench.os, "listdir", return_value=["BAT0"]), \
                     mock.patch.object(bench.os.path, "join", side_effect=fake_join):
                    res = bench.power_state()
                gc.collect()

            self.assertEqual(res, {"BAT0": "Charging"})
            resource_warnings = [
                w for w in caught if issubclass(w.category, ResourceWarning)
            ]
            self.assertEqual(resource_warnings, [])

    def test_write_result_atomic_valid_nested_and_replaces_regular_file(self):
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "nested", "sub", "record.json")
            bench.write_result_atomic(target, '{"v": 1}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"v": 1}\n')

            bench.write_result_atomic(target, '{"v": 2}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"v": 2}\n')

            leftovers = [
                n for n in os.listdir(os.path.dirname(target)) if ".tmp." in n
            ]
            self.assertEqual(leftovers, [])

    def test_write_result_atomic_rejects_empty_trailing_sep_dir_links_and_fifo(self):
        with tempfile.TemporaryDirectory() as td:
            for bad in ("", "   ", os.path.join(td, "dir") + os.sep, td + "/"):
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(bad, "{}\n")

            existing_dir = os.path.join(td, "existing_dir")
            os.makedirs(existing_dir, exist_ok=True)
            with self.assertRaises(ValueError):
                bench.write_result_atomic(existing_dir, "{}\n")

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
                        bench.write_result_atomic(junc, "{}\n")
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(
                            os.path.join(junc, "out.json"), "{}\n"
                        )
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(
                            os.path.join(junc, "sub", "out.json"), "{}\n"
                        )
                finally:
                    subprocess.run(["cmd", "/c", "rmdir", junc], capture_output=True)
            else:
                real_file = os.path.join(td, "real.json")
                with open(real_file, "w", encoding="utf-8") as f:
                    f.write("orig\n")
                link_file = os.path.join(td, "link.json")
                os.symlink(real_file, link_file)
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(link_file, "new\n")

                real_dir = os.path.join(td, "real_dir")
                os.makedirs(real_dir, exist_ok=True)
                link_dir = os.path.join(td, "link_dir")
                os.symlink(real_dir, link_dir)
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(
                        os.path.join(link_dir, "out.json"), "{}\n"
                    )
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(
                        os.path.join(link_dir, "sub", "out.json"), "{}\n"
                    )

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "out.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(fifo, "{}\n")


if __name__ == "__main__":
    unittest.main()
