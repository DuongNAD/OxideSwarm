#!/usr/bin/env python3
"""
benchmarks/grid/test_bench_m15.py - Pure unit tests for bench_m15_quickstart.py.

No network, no cluster, no binary required.
Run: python3 benchmarks/grid/test_bench_m15.py
"""

import datetime
import gc
import importlib.util
import json
import os
import socket
import stat
import subprocess
import sys
import tempfile
import unittest
import urllib.error
import urllib.request
import warnings
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "bench_m15_quickstart.py")
spec = importlib.util.spec_from_file_location("bench_m15_quickstart", SCRIPT)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class BenchM15Tests(unittest.TestCase):
    def test_expected_target_mapping(self):
        self.assertEqual(bench.expected_target("Darwin", "arm64"), ("aarch64-apple-darwin", ".tar.gz"))
        self.assertEqual(bench.expected_target("Darwin", "x86_64"), ("x86_64-apple-darwin", ".tar.gz"))
        self.assertEqual(bench.expected_target("Linux", "x86_64"), ("x86_64-unknown-linux-gnu", ".tar.gz"))
        self.assertEqual(bench.expected_target("Windows", "AMD64"), ("x86_64-pc-windows-msvc", ".zip"))
        with self.assertRaises(ValueError):
            bench.expected_target("Linux", "riscv64")

    def test_aggregate_runs_computes_medians(self):
        runs = [
            {"install_s": 1.0, "master_ready_s": 0.2, "worker_ready_s": 0.5, "first_submit_s": 0.4, "total_s": 2.1, "attestation_checked": True, "submit_exit_code": 0, "submit_stdout_bytes": 8},
            {"install_s": 3.0, "master_ready_s": 0.4, "worker_ready_s": 0.7, "first_submit_s": 0.6, "total_s": 4.7, "attestation_checked": True, "submit_exit_code": 0, "submit_stdout_bytes": 8},
            {"install_s": 2.0, "master_ready_s": 0.3, "worker_ready_s": 0.6, "first_submit_s": 0.5, "total_s": 3.4, "attestation_checked": True, "submit_exit_code": 0, "submit_stdout_bytes": 8},
        ]
        summary = bench.aggregate_runs(runs)
        self.assertEqual(summary["install_s"]["median"], 2.0)
        self.assertEqual(summary["total_s"]["median"], 3.4)
        self.assertEqual(summary["total_s"]["min"], 2.1)
        self.assertEqual(summary["total_s"]["max"], 4.7)
        self.assertTrue(summary["all_attestation_checked"])
        self.assertTrue(summary["all_succeeded"])

    def test_environment_record_and_path_exclude_hostname(self):
        sentinel = "SENTINEL-M15-HOST"
        with mock.patch.object(socket, "gethostname", return_value=sentinel), \
             mock.patch.object(bench.platform, "node", return_value=sentinel):
            hw = bench.hardware()
            osf = bench.os_info()
            with tempfile.TemporaryDirectory() as d:
                out = bench.result_path(d, datetime.datetime(2026, 11, 24), osf)
        dumped = json.dumps({"hardware": hw, "os": osf, "git": bench.git_info()})
        self.assertNotIn(sentinel, dumped)
        self.assertNotIn(sentinel, out)
        self.assertIn("-m15-", os.path.basename(out))

    def test_isolated_env_preserves_gh_config_dir_on_unix_for_install_only(self):
        with tempfile.TemporaryDirectory() as d, mock.patch.object(bench, "IS_WINDOWS", False):
            real_home = os.path.join(d, "real_home")
            real_gh = os.path.join(real_home, ".config", "gh")
            xdg_home = os.path.join(d, "xdg_cfg")
            xdg_gh = os.path.join(xdg_home, "gh")
            explicit_gh = os.path.join(d, "explicit_gh")
            iso_home = os.path.join(d, "iso_home")
            tmp_dir = os.path.join(d, "tmp")
            bin_dir = os.path.join(d, "bin")
            empty_cfg = os.path.join(d, "empty.toml")
            for p in (real_gh, xdg_gh, explicit_gh, iso_home, tmp_dir, bin_dir):
                os.makedirs(p, exist_ok=True)
            with open(empty_cfg, "w", encoding="utf-8") as f:
                f.write("")

            with mock.patch.dict(os.environ, {"HOME": real_home, "PATH": "/usr/bin"}, clear=True):
                env_inst = bench._isolated_env(
                    iso_home, tmp_dir, bin_dir, "http://127.0.0.1:9999", empty_cfg, preserve_gh_config=True
                )
                self.assertEqual(env_inst["HOME"], iso_home)
                self.assertEqual(env_inst["OXIDESWARM_HOME"], os.path.join(iso_home, ".oxideswarm"))
                self.assertEqual(env_inst["GH_CONFIG_DIR"], real_gh)
                self.assertNotIn("XDG_CONFIG_HOME", env_inst)

                env_runtime = bench._isolated_env(
                    iso_home, tmp_dir, bin_dir, "http://127.0.0.1:9999", empty_cfg, preserve_gh_config=False
                )
                self.assertEqual(env_runtime["HOME"], iso_home)
                self.assertNotIn("GH_CONFIG_DIR", env_runtime)

            with mock.patch.dict(
                os.environ,
                {"HOME": real_home, "XDG_CONFIG_HOME": xdg_home, "PATH": "/usr/bin"},
                clear=True,
            ):
                env_xdg = bench._isolated_env(
                    iso_home, tmp_dir, bin_dir, "http://127.0.0.1:9999", empty_cfg, preserve_gh_config=True
                )
                self.assertEqual(env_xdg["GH_CONFIG_DIR"], xdg_gh)
                self.assertNotIn("XDG_CONFIG_HOME", env_xdg)

            with mock.patch.dict(
                os.environ,
                {"HOME": real_home, "XDG_CONFIG_HOME": xdg_home, "GH_CONFIG_DIR": explicit_gh, "PATH": "/usr/bin"},
                clear=True,
            ):
                env_exp = bench._isolated_env(
                    iso_home, tmp_dir, bin_dir, "http://127.0.0.1:9999", empty_cfg, preserve_gh_config=True
                )
                self.assertEqual(env_exp["GH_CONFIG_DIR"], explicit_gh)


class Bug151HardeningTests(unittest.TestCase):
    def test_archive_http_server_refuses_symlinks_reparse_and_non_regular_files(self):
        with tempfile.TemporaryDirectory() as td:
            archive_dir = os.path.join(td, "archives")
            outside_dir = os.path.join(td, "outside")
            os.makedirs(archive_dir, exist_ok=True)
            os.makedirs(outside_dir, exist_ok=True)

            valid = os.path.join(archive_dir, "SHA256SUMS")
            with open(valid, "wb") as f:
                f.write(b"deadbeef  oxideswarm.zip\n")

            secret = os.path.join(outside_dir, "secret.txt")
            with open(secret, "wb") as f:
                f.write(b"TOP_SECRET\n")

            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            with bench._ArchiveHttpServer(archive_dir, "0.4.10") as srv:
                with opener.open(srv.base_url + "/v0.4.10/SHA256SUMS", timeout=5) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertEqual(resp.read(), b"deadbeef  oxideswarm.zip\n")

                if os.name == "nt":
                    junc = os.path.join(archive_dir, "escape_junc")
                    res = subprocess.run(
                        ["cmd", "/c", "mklink", "/J", junc, outside_dir],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
                    try:
                        with self.assertRaises(urllib.error.HTTPError) as ctx:
                            opener.open(srv.base_url + "/v0.4.10/escape_junc", timeout=5)
                        self.assertEqual(ctx.exception.code, 404)
                        ctx.exception.close()
                    finally:
                        subprocess.run(["cmd", "/c", "rmdir", junc], capture_output=True)

                    # Simulate a symlink file entry on Windows (no SeCreateSymbolicLinkPrivilege needed).
                    fake_lstat = os.stat_result((stat.S_IFLNK | 0o777, 0, 0, 1, 0, 0, 0, 0, 0, 0))
                    orig_lstat = os.lstat

                    def patched_lstat(p, *a, **kw):
                        if os.path.basename(p) == "SHA256SUMS":
                            return fake_lstat
                        return orig_lstat(p, *a, **kw)

                    with mock.patch.object(bench.os, "lstat", side_effect=patched_lstat):
                        with self.assertRaises(urllib.error.HTTPError) as ctx:
                            opener.open(srv.base_url + "/v0.4.10/SHA256SUMS", timeout=5)
                        self.assertEqual(ctx.exception.code, 404)
                        ctx.exception.close()
                else:
                    link_path = os.path.join(archive_dir, "leak.txt")
                    os.symlink(secret, link_path)
                    with self.assertRaises(urllib.error.HTTPError) as ctx:
                        opener.open(srv.base_url + "/v0.4.10/leak.txt", timeout=5)
                    self.assertEqual(ctx.exception.code, 404)
                    ctx.exception.close()

                    if hasattr(os, "mkfifo"):
                        fifo_path = os.path.join(archive_dir, "hang.fifo")
                        os.mkfifo(fifo_path)
                        with self.assertRaises(urllib.error.HTTPError) as ctx:
                            opener.open(srv.base_url + "/v0.4.10/hang.fifo", timeout=5)
                        self.assertEqual(ctx.exception.code, 404)
                        ctx.exception.close()

    def test_tail_text_seeks_bounded_and_refuses_links(self):
        with tempfile.TemporaryDirectory() as td:
            big_log = os.path.join(td, "master.log")
            with open(big_log, "wb") as f:
                f.write(b"X" * (128 * 1024))
                f.write(b"TAIL_MARKER_BUG151\n")

            read_sizes = []
            orig_open = open

            class TrackingFile:
                def __init__(self, inner):
                    self._inner = inner

                def __enter__(self):
                    return self

                def __exit__(self, *a):
                    self._inner.close()

                def seek(self, *a, **kw):
                    return self._inner.seek(*a, **kw)

                def read(self, n=-1):
                    read_sizes.append(n)
                    return self._inner.read(n)

            def wrapped_open(path, mode="r", *a, **kw):
                return TrackingFile(orig_open(path, mode, *a, **kw))

            with mock.patch("builtins.open", side_effect=wrapped_open):
                tail = bench._tail_text(big_log, max_bytes=4096)

            self.assertIn("TAIL_MARKER_BUG151", tail)
            self.assertLessEqual(len(tail), 4096)
            self.assertTrue(read_sizes and all(0 < n <= 4096 for n in read_sizes))

            if os.name == "nt":
                fake_lstat = os.stat_result((stat.S_IFLNK | 0o777, 0, 0, 1, 0, 0, 0, 0, 0, 0))
                with mock.patch.object(bench.os, "lstat", return_value=fake_lstat):
                    self.assertEqual(bench._tail_text(big_log), "")
            else:
                link_log = os.path.join(td, "link.log")
                os.symlink(big_log, link_log)
                self.assertEqual(bench._tail_text(link_log), "")

    def test_spawn_logged_closes_parent_fd_immediately_and_on_error(self):
        with tempfile.TemporaryDirectory() as td:
            log_path = os.path.join(td, "master.log")
            fake_proc = mock.MagicMock()

            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                with mock.patch.object(bench.subprocess, "Popen", return_value=fake_proc):
                    proc = bench._spawn_logged([sys.executable, "--version"], log_path, {}, {})
                self.assertIs(proc, fake_proc)
                # Parent handle must already be closed (unlink succeeds on Windows too).
                os.unlink(log_path)

                err_log = os.path.join(td, "err.log")
                with mock.patch.object(bench.subprocess, "Popen", side_effect=OSError("boom")):
                    with self.assertRaises(OSError):
                        bench._spawn_logged([sys.executable], err_log, {}, {})
                os.unlink(err_log)
                gc.collect()

            resource_warnings = [w for w in caught if issubclass(w.category, ResourceWarning)]
            self.assertEqual(resource_warnings, [])

    def test_write_result_atomic_valid_nested_and_rejects_bad_targets(self):
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "nested", "m15", "record.json")
            bench.write_result_atomic(target, '{"ok": 1}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"ok": 1}\n')

            bench.write_result_atomic(target, '{"ok": 2}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"ok": 2}\n')

            leftovers = [n for n in os.listdir(os.path.dirname(target)) if ".tmp." in n]
            self.assertEqual(leftovers, [])

            for bad in ("", "   ", os.path.join(td, "d") + os.sep, td + "/"):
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
                        bench.write_result_atomic(os.path.join(junc, "out.json"), "{}\n")
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(os.path.join(junc, "sub", "out.json"), "{}\n")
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
                    bench.write_result_atomic(os.path.join(link_dir, "out.json"), "{}\n")
                with self.assertRaises(ValueError):
                    bench.write_result_atomic(os.path.join(link_dir, "sub", "out.json"), "{}\n")

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "out.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        bench.write_result_atomic(fifo, "{}\n")


if __name__ == "__main__":
    unittest.main()
