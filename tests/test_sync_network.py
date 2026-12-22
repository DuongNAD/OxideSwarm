#!/usr/bin/env python3
"""Tests for scripts/sync_network/sync_network.py (BUG-157).

Standard library only; loopback only, and the sync folder is a temporary directory.
"""

import importlib.util
import os
import socket
import tempfile
import threading
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "scripts", "sync_network", "sync_network.py")
spec = importlib.util.spec_from_file_location("sync_network", SCRIPT)
sync_network = importlib.util.module_from_spec(spec)
spec.loader.exec_module(sync_network)


class SyncNetworkTests(unittest.TestCase):
    def test_server_timeout_ends_the_server_when_no_ping_arrives(self):
        real_server = sync_network.PingHttpServer
        loopback = lambda _address, handler: real_server(("127.0.0.1", 0), handler)
        with tempfile.TemporaryDirectory() as td, mock.patch.object(sync_network, "PingHttpServer", loopback):
            server = threading.Thread(
                target=sync_network.run_server, args=(td,), kwargs={"timeout": 0.2}, daemon=True
            )
            server.start()
            server.join(30)  # only a bound for the failing case, which never returns
            self.assertFalse(server.is_alive())

    def test_the_server_starts_without_a_reverse_dns_lookup(self):
        with mock.patch.object(socket, "getfqdn", side_effect=AssertionError("DNS lookup")):
            server = sync_network.PingHttpServer(("127.0.0.1", 0), sync_network.PingHttpHandler)
        self.addCleanup(server.server_close)
        self.assertEqual((server.server_name, server.server_port), server.server_address)

    def test_a_shared_folder_file_is_read_with_a_bound(self):
        with tempfile.TemporaryDirectory() as td:
            path = os.path.join(td, "claim_win.json")
            with open(path, "w", encoding="utf-8") as f:
                f.write("x" * (sync_network.MAX_SYNC_READ_CHARS + 1))
            self.assertIsNone(sync_network.safe_read(path, delay=0))

    def test_address_probe_closes_its_socket_when_connect_fails(self):
        probe = mock.MagicMock()
        probe.__enter__.return_value = probe
        probe.connect.side_effect = OSError("unreachable")
        with mock.patch.object(sync_network.socket, "socket", return_value=probe), \
             mock.patch.object(sync_network.socket, "gethostbyname", side_effect=socket.gaierror):
            self.assertEqual(sync_network.get_local_lan_ip(), "127.0.0.1")
        self.assertEqual(probe.__exit__.call_count + probe.close.call_count, 3)


if __name__ == "__main__":
    unittest.main()
