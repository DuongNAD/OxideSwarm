#!/usr/bin/env python3
"""Unit tests for scripts/sync_network/sync_network.py (BUG-157).

Standard library only; no network binding or external connections.
"""

from __future__ import annotations

import argparse
import gc
import importlib.util
import os
import socket
import stat
import subprocess
import tempfile
import unittest
import warnings
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, ".."))
SCRIPT = os.path.join(REPO, "scripts", "sync_network", "sync_network.py")
spec = importlib.util.spec_from_file_location("sync_network", SCRIPT)
sync_network = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sync_network)


class Bug157SyncNetworkTests(unittest.TestCase):
    def test_get_local_lan_ip_closes_socket_on_connect_error(self) -> None:
        closed_flags: list[bool] = []

        class FailingUdpSocket(socket.socket):
            def connect(self, address):
                raise OSError("network unreachable")

            def close(self):
                closed_flags.append(True)
                super().close()

        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", ResourceWarning)
            with mock.patch.object(sync_network.socket, "socket", side_effect=lambda *a, **kw: FailingUdpSocket(*a, **kw)), \
                 mock.patch.object(sync_network.socket, "gethostbyname", side_effect=OSError("no host")):
                ip = sync_network.get_local_lan_ip()
            gc.collect()

        self.assertEqual(ip, "127.0.0.1")
        self.assertEqual(len(closed_flags), 3)
        resource_warnings = [w for w in caught if issubclass(w.category, ResourceWarning)]
        self.assertEqual(resource_warnings, [])

    def test_atomic_write_valid_nested_and_rejects_bad_paths_links_and_fifo(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            target = os.path.join(td, "nested", "state", "claim.json")
            sync_network.atomic_write(target, '{"v": 1}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"v": 1}\n')

            sync_network.atomic_write(target, '{"v": 2}\n')
            with open(target, "r", encoding="utf-8") as f:
                self.assertEqual(f.read(), '{"v": 2}\n')

            leftovers = [n for n in os.listdir(os.path.dirname(target)) if ".tmp" in n]
            self.assertEqual(leftovers, [])

            for bad in ("", "   ", os.path.join(td, "d") + os.sep, td + "/"):
                with self.assertRaises(ValueError):
                    sync_network.atomic_write(bad, "x\n")

            existing_dir = os.path.join(td, "existing_dir")
            os.makedirs(existing_dir, exist_ok=True)
            with self.assertRaises(ValueError):
                sync_network.atomic_write(existing_dir, "x\n")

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
                        sync_network.atomic_write(junc, "x\n")
                    with self.assertRaises(ValueError):
                        sync_network.atomic_write(os.path.join(junc, "out.txt"), "x\n")
                    with self.assertRaises(ValueError):
                        sync_network.atomic_write(os.path.join(junc, "sub", "out.txt"), "x\n")
                finally:
                    subprocess.run(["cmd", "/c", "rmdir", junc], capture_output=True)
            else:
                real_file = os.path.join(td, "real.txt")
                with open(real_file, "w", encoding="utf-8") as f:
                    f.write("orig\n")
                link_file = os.path.join(td, "link.txt")
                os.symlink(real_file, link_file)
                with self.assertRaises(ValueError):
                    sync_network.atomic_write(link_file, "new\n")

                real_dir = os.path.join(td, "real_dir")
                os.makedirs(real_dir, exist_ok=True)
                link_dir = os.path.join(td, "link_dir")
                os.symlink(real_dir, link_dir)
                with self.assertRaises(ValueError):
                    sync_network.atomic_write(os.path.join(link_dir, "out.txt"), "x\n")
                with self.assertRaises(ValueError):
                    sync_network.atomic_write(os.path.join(link_dir, "sub", "out.txt"), "x\n")

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "out.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        sync_network.atomic_write(fifo, "x\n")

    def test_safe_read_refuses_links_non_regular_and_oversized(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            good = os.path.join(td, "good.txt")
            with open(good, "wb") as f:
                f.write("\ufeffhello\n".encode("utf-8"))
            self.assertEqual(sync_network.safe_read(good, retries=1, delay=0), "hello\n")

            big = os.path.join(td, "big.txt")
            with open(big, "wb") as f:
                f.write(b"A" * 64)
            with mock.patch.object(sync_network, "MAX_SYNC_READ_BYTES", 16):
                self.assertIsNone(sync_network.safe_read(big, retries=1, delay=0))

            if os.name == "nt":
                fake_lstat = os.stat_result((stat.S_IFLNK | 0o777, 0, 0, 1, 0, 0, 0, 0, 0, 0))
                with mock.patch.object(sync_network.os, "lstat", return_value=fake_lstat):
                    self.assertIsNone(sync_network.safe_read(good, retries=1, delay=0))
            else:
                link = os.path.join(td, "link.txt")
                os.symlink(good, link)
                self.assertIsNone(sync_network.safe_read(link, retries=1, delay=0))

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(td, "in.fifo")
                    os.mkfifo(fifo)
                    self.assertIsNone(sync_network.safe_read(fifo, retries=1, delay=0))

    def test_run_server_sets_socket_timeout_and_uses_monotonic(self) -> None:
        seen_timeouts: list[object] = []
        now = [100.0]

        class FakeServer:
            def __init__(self, _addr, _handler):
                self.timeout = None
                self.on_ping_callback = None
                self.closed = False

            def handle_request(self):
                seen_timeouts.append(self.timeout)
                if len(seen_timeouts) > 5:
                    raise RuntimeError("run_server did not stop via monotonic timeout")
                now[0] += 0.6

            def server_close(self):
                self.closed = True

        with tempfile.TemporaryDirectory() as td:
            with mock.patch.object(sync_network, "HTTPServer", FakeServer), \
                 mock.patch.object(sync_network, "publish_identity_files", return_value={}), \
                 mock.patch.object(sync_network.time, "monotonic", side_effect=lambda: now[0]):
                sync_network.run_server(td, port=8085, max_pings=None, timeout=1.0)

        self.assertGreaterEqual(len(seen_timeouts), 2)
        self.assertTrue(all(isinstance(t, (int, float)) and 0 < t <= 1.0 for t in seen_timeouts))

    def test_validate_cli_args_rejects_invalid_bounds(self) -> None:
        def make_args(**overrides):
            base = dict(port=8085, max_pings=None, timeout=None, observe_time=15.0)
            base.update(overrides)
            return argparse.Namespace(**base)

        sync_network.validate_cli_args(make_args())
        for bad in (
            make_args(port=0),
            make_args(port=65536),
            make_args(max_pings=0),
            make_args(timeout=0.0),
            make_args(timeout=float("nan")),
            make_args(timeout=float("inf")),
            make_args(observe_time=-1.0),
            make_args(observe_time=float("nan")),
            make_args(observe_time=float("inf")),
        ):
            with self.assertRaises(ValueError):
                sync_network.validate_cli_args(bad)


if __name__ == "__main__":
    unittest.main()
