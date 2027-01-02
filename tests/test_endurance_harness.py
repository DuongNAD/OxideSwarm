#!/usr/bin/env python3
"""
tests/test_endurance_harness.py - Unit tests for benchmarks/endurance/endurance.py (TEST-24).

Standard library only; requires no built oxideswarm binary. Tests the seeded generators,
disk space guard, TaskLedger, D2/D3 threshold math, loopback ThrottleProxy against a
local TCP echo server, process/directory samplers, and record redaction/privacy checks.

Run:   python3 tests/test_endurance_harness.py
"""

from __future__ import annotations

import ast
import copy
import datetime
import hashlib
import importlib.util
import inspect
import io
import json
import os
import random
import re
import secrets
import shutil
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import types
import unittest
import urllib.error
import urllib.request
from collections import namedtuple
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(HERE, "..", "benchmarks", "endurance", "endurance.py")
spec = importlib.util.spec_from_file_location("endurance", SCRIPT)
endurance = importlib.util.module_from_spec(spec)
spec.loader.exec_module(endurance)

Usage = namedtuple("Usage", ["total", "used", "free"])


def _start_echo_server():
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(16)
    srv.settimeout(0.2)
    stop = threading.Event()
    conns = []

    def handle(conn):
        try:
            while not stop.is_set():
                try:
                    data = conn.recv(65536)
                except socket.timeout:
                    continue
                if not data:
                    break
                conn.sendall(data)
        except OSError:
            pass
        finally:
            try:
                conn.close()
            except OSError:
                pass

    def serve():
        while not stop.is_set():
            try:
                c, _ = srv.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            c.settimeout(0.5)
            try:
                c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            conns.append(c)
            threading.Thread(target=handle, args=(c,), daemon=True).start()

    t = threading.Thread(target=serve, daemon=True)
    t.start()

    def close():
        stop.set()
        try:
            srv.close()
        except OSError:
            pass
        for c in list(conns):
            try:
                c.close()
            except OSError:
                pass
        t.join(timeout=2.0)

    return srv.getsockname(), close


class SeededGeneratorTests(unittest.TestCase):
    def test_seeded_file_is_deterministic_and_differs_across_seeds(self):
        with tempfile.TemporaryDirectory() as td:
            p1 = os.path.join(td, "f1.bin")
            p2 = os.path.join(td, "f2.bin")
            p3 = os.path.join(td, "f3.bin")
            m1 = endurance.generate_seeded_file(p1, 150000, seed=42, chunk_bytes=32768)
            m2 = endurance.generate_seeded_file(p2, 150000, seed=42, chunk_bytes=32768)
            m3 = endurance.generate_seeded_file(p3, 150000, seed=43, chunk_bytes=32768)
            self.assertEqual(m1, m2)
            self.assertNotEqual(m1["sha256"], m3["sha256"])
            self.assertEqual(endurance.sha256_file(p1), (150000, m1["sha256"]))
            with open(p1, "rb") as f1, open(p2, "rb") as f2:
                self.assertEqual(f1.read(), f2.read())

    def test_seeded_tree_is_deterministic(self):
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
            ta = endurance.generate_seeded_tree(os.path.join(a, "tree"), 25, seed=99, shards=5)
            tb = endurance.generate_seeded_tree(os.path.join(b, "tree"), 25, seed=99, shards=5)
            self.assertEqual(ta, tb)
            self.assertEqual(ta["files"], 25)
            self.assertGreaterEqual(ta["total_bytes"], 25 * endurance.KIB)
            self.assertEqual(endurance.dir_bytes(os.path.join(a, "tree")), ta["total_bytes"])


class TaskLedgerTests(unittest.TestCase):
    def test_clean_audit_passes(self):
        ledger = endurance.TaskLedger()
        ledger.record_submit("t1", expected_hash="abc", expected_outcome="ok")
        ledger.record_submit("t2", expected_hash=None, expected_outcome="fail")
        ledger.record_result("t1", actual_hash="abc", outcome="ok")
        ledger.record_result("t2", actual_hash=None, outcome="fail")
        audit = ledger.audit()
        self.assertTrue(audit["ok"])
        self.assertEqual(audit["submitted"], 2)
        self.assertEqual(audit["completed"], 2)

    def test_detects_lost_duplicate_mismatch_and_unexpected_outcome(self):
        ledger = endurance.TaskLedger()
        ledger.record_submit("t_lost", expected_hash="aaa")
        ledger.record_submit("t_dup", expected_hash="bbb")
        ledger.record_submit("t_bad_hash", expected_hash="ccc")
        ledger.record_submit("t_bad_out", expected_outcome="ok")

        ledger.record_result("t_dup", actual_hash="bbb", outcome="ok")
        ledger.record_result("t_dup", actual_hash="bbb", outcome="ok")
        ledger.record_result("t_bad_hash", actual_hash="zzz", outcome="ok")
        ledger.record_result("t_bad_out", outcome="fail")

        audit = ledger.audit()
        self.assertFalse(audit["ok"])
        self.assertEqual(audit["lost_tasks"], ["t_lost"])
        self.assertEqual(audit["duplicate_results"], ["t_dup"])
        self.assertEqual(len(audit["hash_mismatches"]), 1)
        self.assertEqual(audit["hash_mismatches"][0]["task_id"], "t_bad_hash")
        self.assertEqual(len(audit["unexpected_outcomes"]), 1)
        self.assertEqual(audit["unexpected_outcomes"][0]["task_id"], "t_bad_out")


class DiskAndThresholdTests(unittest.TestCase):
    def test_disk_check_formula_and_refusal(self):
        self.assertEqual(endurance.required_free_bytes(8 * endurance.GIB), 34 * endurance.GIB)
        self.assertEqual(endurance.required_free_bytes(3 * endurance.GIB), 19 * endurance.GIB)
        need_3g = endurance.required_free_bytes(3 * endurance.GIB)

        with mock.patch.object(endurance.shutil, "disk_usage", return_value=Usage(100 * endurance.GIB, 82 * endurance.GIB, need_3g - 1)):
            with self.assertRaises(RuntimeError):
                endurance.check_free_space(".", 3 * endurance.GIB)

        with mock.patch.object(endurance.shutil, "disk_usage", return_value=Usage(100 * endurance.GIB, 81 * endurance.GIB, need_3g)):
            res = endurance.check_free_space(".", 3 * endurance.GIB)
            self.assertTrue(res["ok"])
            self.assertEqual(res["required_bytes"], need_3g)

    def test_threshold_arithmetic(self):
        self.assertTrue(endurance.check_t1_memory_flat(100 * endurance.MIB, 228 * endurance.MIB)["passed"])
        self.assertFalse(endurance.check_t1_memory_flat(100 * endurance.MIB, 229 * endurance.MIB)["passed"])

        # Small baseline uses 32 MiB floor; large baseline uses 10%
        self.assertTrue(endurance.check_memory_plateau(100 * endurance.MIB, 132 * endurance.MIB)["passed"])
        self.assertFalse(endurance.check_memory_plateau(100 * endurance.MIB, 133 * endurance.MIB)["passed"])
        self.assertTrue(endurance.check_memory_plateau(500 * endurance.MIB, 550 * endurance.MIB)["passed"])
        self.assertFalse(endurance.check_memory_plateau(500 * endurance.MIB, 551 * endurance.MIB)["passed"])

        self.assertTrue(endurance.check_handle_plateau(200, 220)["passed"])
        self.assertFalse(endurance.check_handle_plateau(200, 221)["passed"])

        self.assertTrue(endurance.check_p99_ratio(10.0, 15.0)["passed"])
        self.assertFalse(endurance.check_p99_ratio(10.0, 15.1)["passed"])

        # Absolute floor avoids failing on tiny-baseline ratios while preserving 1.5x above floor
        small_jit = endurance.check_p99_ratio(32.0, 85.0, max_ratio=1.5, floor_ms=100.0)
        self.assertTrue(small_jit["passed"])
        self.assertEqual(small_jit["floor_ms"], 100.0)
        self.assertEqual(small_jit["limit_ms"], 100.0)
        self.assertFalse(endurance.check_p99_ratio(32.0, 100.1, max_ratio=1.5, floor_ms=100.0)["passed"])
        big_pass = endurance.check_p99_ratio(80.0, 120.0, max_ratio=1.5, floor_ms=100.0)
        self.assertTrue(big_pass["passed"])
        self.assertEqual(big_pass["limit_ms"], 120.0)
        self.assertFalse(endurance.check_p99_ratio(80.0, 120.1, max_ratio=1.5, floor_ms=100.0)["passed"])
        with self.assertRaises(ValueError):
            endurance.check_p99_ratio(10.0, 15.0, floor_ms=-1.0)

        self.assertEqual(endurance.theoretical_single_blob_bound_mib_per_s(100.0), 40.0)
        self.assertIsNone(endurance.theoretical_single_blob_bound_mib_per_s(0.0))

    def test_parse_inputs_line(self):
        line = "Inputs: 20000 files (165.4 MiB); sent 20001 of 20001 blobs (166.1 MiB), 0 already on the master\n"
        parsed = endurance.parse_inputs_line(line)
        self.assertEqual(parsed["files"], 20000)
        self.assertEqual(parsed["blobs_sent"], 20001)
        self.assertEqual(parsed["blobs_already_on_master"], 0)
        self.assertIsNone(endurance.parse_inputs_line("no match"))


class ThrottleProxyTests(unittest.TestCase):
    def test_rejects_non_loopback_listen_host(self):
        with self.assertRaises(ValueError):
            endurance.ThrottleProxy("127.0.0.1", 8088, listen_host="0.0.0.0")

    def test_token_bucket_preserves_oversleep_and_caps_idle_credit(self):
        clock = [0.0]
        wait_mult = [1.0]

        def fake_monotonic():
            return clock[0]

        class FakeCondition:
            def __init__(self, lock):
                self._lock = lock

            def wait(self, timeout=None):
                clock[0] += (timeout or 0.0) * wait_mult[0]

            def notify_all(self):
                pass

        with (
            mock.patch.object(endurance.time, "monotonic", side_effect=fake_monotonic),
            mock.patch.object(endurance.threading, "Condition", FakeCondition),
        ):
            # 1) Long idle before starting caps idle burst credit at <= 4096 B.
            wait_mult[0] = 3.0
            bucket = endurance.TokenBucket(500_000.0)  # 4.0 Mbit/s
            clock[0] = 60.0
            bucket.consume(4_096)
            self.assertEqual(clock[0], 60.0)
            clock[0] = 120.0
            bucket.consume(5_000)
            self.assertGreater(clock[0], 120.0)

            # 2) Oversleep credit from wait() is preserved for the immediate next active chunk.
            clock[0] = 180.0
            bucket.consume(17_500)
            t_after_first = clock[0]
            clock[0] += 0.001
            bucket.consume(17_500)
            self.assertAlmostEqual(clock[0], t_after_first + 0.001, places=6)

            # 3) Both nominal (1.0x) and oversleep (3.0x) schedules hold +-10% (3.6..4.4 Mbit/s) over 512 KiB.
            total = 512 * endurance.KIB
            for idx, mult in enumerate((1.0, 3.0)):
                wait_mult[0] = mult
                b = endurance.TokenBucket(500_000.0)
                t0 = 300.0 + idx * 100.0
                clock[0] = t0
                rem = total
                while rem > 0:
                    step = min(17_500, rem)
                    b.consume(step)
                    rem -= step
                dt = clock[0] - t0
                mbps = (total * 8.0) / (dt * 1_000_000.0)
                self.assertGreaterEqual(mbps, 3.6, f"mult={mult} too slow: {mbps:.3f} Mbps ({dt:.3f}s)")
                self.assertLessEqual(mbps, 4.4, f"mult={mult} too fast: {mbps:.3f} Mbps ({dt:.3f}s)")

    def test_echo_integrity_rate_accuracy_and_cut_links(self):
        (echo_host, echo_port), close_echo = _start_echo_server()
        proxy = endurance.ThrottleProxy(echo_host, echo_port, rate_mbps=4.0, delay_ms=0.0).start()
        try:
            payload = random.Random(1234).randbytes(512 * endurance.KIB)
            expected_sha = hashlib.sha256(payload).hexdigest()

            sock = socket.create_connection((proxy.listen_host, proxy.port), timeout=15.0)
            sock.settimeout(15.0)
            try:
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            received = bytearray()

            def _recv_all():
                while len(received) < len(payload):
                    chunk = sock.recv(65536)
                    if not chunk:
                        break
                    received.extend(chunk)

            rt = threading.Thread(target=_recv_all, daemon=True)
            t0 = time.perf_counter()
            rt.start()
            sock.sendall(payload)
            rt.join(timeout=20.0)
            dt = time.perf_counter() - t0
            sock.close()

            self.assertEqual(len(received), len(payload))
            self.assertEqual(hashlib.sha256(bytes(received)).hexdigest(), expected_sha)
            self.assertEqual(proxy.bytes_c2s, len(payload))
            self.assertEqual(proxy.bytes_s2c, len(payload))
            # 512 KiB = 4.194 Mbit; 4.0 Mbit/s => >= 0.953 s (upper bound immune to runner starvation; see design 0087).
            measured_mbps = (len(payload) * 8.0) / (dt * 1_000_000.0)
            print(f"ThrottleProxy echo: {measured_mbps:.3f} Mbps in {dt:.3f}s")
            self.assertLessEqual(measured_mbps, 4.4, f"rate too fast: {measured_mbps:.3f} Mbps ({dt:.3f}s)")

            # Verify cut_links interrupts an active connection
            s2 = socket.create_connection((proxy.listen_host, proxy.port), timeout=5.0)
            s2.settimeout(3.0)
            try:
                s2.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            except OSError:
                pass
            s2.sendall(b"ping")
            self.assertEqual(s2.recv(4), b"ping")
            proxy.cut_links(pause_s=0.3)
            data = s2.recv(16)
            self.assertEqual(data, b"")
            s2.close()
        finally:
            proxy.stop()
            close_echo()


class SamplerAndPrivacyTests(unittest.TestCase):
    def test_sample_processes_and_dirs_on_current_process(self):
        with tempfile.TemporaryDirectory() as td:
            with open(os.path.join(td, "a.bin"), "wb") as f:
                f.write(b"x" * 1234)
            dirs = endurance.sample_dirs({"store": td})
            self.assertEqual(dirs["store"], 1234)

        procs = endurance.sample_processes({"self": os.getpid()})
        self.assertIn("self", procs)
        me = procs["self"]
        self.assertGreater(me["rss_bytes"], 0)
        self.assertGreater(me["handles"], 0)
        self.assertGreater(me["threads"], 0)
        self.assertGreaterEqual(me["cpu_seconds"], 0.0)

    def test_record_privacy_redacts_host_user_path_and_ip(self):
        sentinel_host = "SENTINEL-HOST-ENDURANCE"
        sentinel_user = "sentineluser99"
        private_ip = "192.168.250.42"
        win_path = r"C:\Users\%s\AppData\Local\secret.txt" % sentinel_user

        with mock.patch.object(socket, "gethostname", return_value=sentinel_host), \
             mock.patch.object(endurance.platform, "node", return_value=sentinel_host), \
             mock.patch.dict(os.environ, {"USERNAME": sentinel_user, "USER": sentinel_user}), \
             mock.patch.object(endurance.getpass, "getuser", return_value=sentinel_user):
            hw = endurance.hardware()
            osf = endurance.os_info()
            raw_err = "connect to %s failed from %s (%s)" % (private_ip, win_path, sentinel_host)
            cleaned = endurance.redact_text(raw_err)
            self.assertNotIn(sentinel_host, cleaned)
            self.assertNotIn(sentinel_user, cleaned)
            self.assertNotIn(private_ip, cleaned)
            self.assertNotIn("AppData", cleaned)

            record = {
                "benchmark": "TEST-24",
                "date_utc": "2026-11-19T00:00:00Z",
                "hardware": hw,
                "os": osf,
                "error": cleaned,
            }
            with tempfile.TemporaryDirectory() as d:
                out = endurance.result_path(d, datetime.datetime(2026, 11, 19), "loopback", osf, hw)
                self.assertNotIn(sentinel_host, out)
                write_res = endurance.write_record(out, record)
                self.assertFalse(write_res["quarantined"])
                text = write_res["text"]
                self.assertNotIn(sentinel_host, text)
                self.assertNotIn(sentinel_user, text)
                self.assertNotIn(private_ip, text)

                # Unredacted leak must be rejected by assert_record_private
                with self.assertRaises(ValueError):
                    endurance.assert_record_private(json.dumps({"leak": private_ip}))
                with self.assertRaises(ValueError):
                    endurance.assert_record_private(json.dumps({"leak": sentinel_host}))

    def test_privacy_whole_token_matching_and_quarantine(self):
        # Short tokens like 'ubuntu' or 'max' must NOT match '-Ubuntu' or 'max_cpu_seconds'
        with mock.patch.object(socket, "gethostname", return_value="max-host.local"), \
             mock.patch.object(endurance.platform, "node", return_value="max-host"), \
             mock.patch.dict(os.environ, {"USERNAME": "max", "USER": "ubuntu"}), \
             mock.patch.object(endurance.getpass, "getuser", return_value="ubuntu"):
            benign = {
                "os": {"version": "5.15.0-100-Ubuntu"},
                "summary": {"max_cpu_seconds": 12.5, "max-rate": "ok"},
            }
            with tempfile.TemporaryDirectory() as d:
                target = os.path.join(d, "ok.json")
                res = endurance.write_record(target, benign)
                self.assertFalse(res["quarantined"])
                self.assertEqual(res["hits"], [])
                self.assertTrue(os.path.isfile(target))

                # Actual standalone leak in a nested field goes to <stem>.quarantine.json without raising
                leaked = {
                    "os": {"version": "5.15.0-100-Ubuntu"},
                    "scenarios": [{"id": "T1", "error": "failed on max-host via ubuntu"}],
                }
                qtarget = os.path.join(d, "bad.json")
                qres = endurance.write_record(qtarget, leaked)
                self.assertTrue(qres["quarantined"])
                self.assertFalse(os.path.exists(qtarget))
                self.assertTrue(os.path.isfile(qres["path"]))
                self.assertTrue(qres["path"].endswith(".quarantine.json"))
                self.assertEqual(qres["hits"][0]["field"], "$.scenarios[0].error")

    def test_transfer_link_and_remote_arg_validation(self):
        ap = endurance.build_parser()
        endurance.validate_transfer_args(ap.parse_args(["transfer"]))

        for bad_argv in (
            ["transfer", "--link", "unknown"],
            ["transfer", "--master", "127.0.0.1:8088"],
            ["transfer", "--secret-file", "secret.txt"],
            ["transfer", "--insecure"],
            ["transfer", "--link", "lan-tcp"],
            ["transfer", "--link", "lan-tcp", "--master", "192.0.2.10:18188"],
            ["transfer", "--link", "lan-quic", "--secret-file", "secret.txt"],
            ["transfer", "--link", "quic-relay"],
        ):
            bad_args = ap.parse_args(bad_argv)
            with self.assertRaises(ValueError, msg="expected ValueError for %s" % bad_argv):
                endurance.validate_transfer_args(bad_args)

        for ok_argv in (
            ["transfer", "--link", "lan-tcp", "--master", "192.0.2.10:18188", "--secret-file", "secret.txt"],
            ["transfer", "--link", "lan-quic", "--master", "@ticket.txt", "--insecure"],
            ["transfer", "--link", "quic-relay", "--master", "{\"id\":\"abcd\"}", "--secret-file", "secret.txt"],
        ):
            endurance.validate_transfer_args(ap.parse_args(ok_argv))

    def test_resolve_master_arg_and_p2p_ticket_privacy(self):
        with tempfile.TemporaryDirectory() as d:
            tfile = os.path.join(d, "master.ticket")
            ticket = '{"id":"' + ("a" * 64) + '","addrs":[{"Relay":"https://relay.example./"},{"Ip":"192.0.2.10:1234"},{"Ip":"[2001:db8::1]:1234"}]}'
            with open(tfile, "w", encoding="utf-8") as f:
                f.write(ticket + "\n")

            self.assertEqual(endurance.resolve_master_arg("@" + tfile), ticket)
            self.assertEqual(endurance.resolve_master_arg("127.0.0.1:18188"), "127.0.0.1:18188")
            with self.assertRaises(ValueError):
                endurance.resolve_master_arg("@" + os.path.join(d, "missing.ticket"))

            scrubbed = endurance.redact_text(
                f"connect failed ticket={ticket} via [2001:db8::2]:999 and [::1]:80",
                extra_secrets=[tfile],
            )
            self.assertIn("<p2p-ticket>", scrubbed)
            self.assertIn("<ipv6>", scrubbed)
            self.assertIn("[::1]:80", scrubbed)
            self.assertNotIn("a" * 32, scrubbed)

            hits = endurance.find_privacy_hits({"msg": ticket})
            self.assertTrue(hits)
            self.assertEqual(hits[0]["field"], "$.msg")

            sec = os.path.join(d, "lab.secret")
            rc = endurance.RemoteEnduranceCluster(
                "/bin/echo",
                os.path.join(d, "rc"),
                ticket,
                secret_file=sec,
                require_tags=["os:windows", "iso:fs"],
                target_worker="win-case-lab",
            )
            try:
                cmd = rc.build_cli_cmd(["submit", "--wait", "--", "echo", "hi"])
                self.assertIn("--secret-file", cmd)
                self.assertIn(os.path.abspath(sec), cmd)
                self.assertIn("--worker", cmd)
                self.assertIn("win-case-lab", cmd)
                self.assertIn("--require-tag", cmd)
                self.assertIn("os:windows", cmd)
                self.assertIn("iso:fs", cmd)
                self.assertLess(cmd.index("--require-tag"), cmd.index("--"))
                wcmd = rc.build_cli_cmd(["workers", "--json"])
                self.assertNotIn("--require-tag", wcmd)
                self.assertNotIn("--worker", wcmd)
                self.assertFalse(rc._matches_tags({"name": "win-case-lab", "tags": ["os:windows", "iso:fs", "state:disconnected"]}))
                self.assertTrue(rc._matches_tags({"name": "win-case-lab", "tags": ["os:windows", "iso:fs", "state:busy"]}))
                self.assertTrue(rc._matches_tags({"name": "win-case-lab", "tags": ["os:windows", "iso:fs", "state:connected"]}))
            finally:
                rc.stop()


class SoakHarnessTests(unittest.TestCase):
    def test_parse_duration_seconds_and_soak_arg_validation(self):
        self.assertEqual(endurance.parse_duration_seconds("180s"), 180.0)
        self.assertEqual(endurance.parse_duration_seconds("45m"), 2700.0)
        self.assertEqual(endurance.parse_duration_seconds("24h"), 86400.0)
        self.assertAlmostEqual(endurance.parse_duration_seconds("1.5h"), 5400.0)
        self.assertEqual(endurance.parse_duration_seconds("90"), 90.0)
        for bad in ("", "0", "-5m", "10w", "abc"):
            with self.assertRaises(ValueError):
                endurance.parse_duration_seconds(bad)

        ap = endurance.build_parser()
        parsed = endurance.validate_soak_args(ap.parse_args(["soak", "--duration", "45m", "--fault-scale", "0.25"]))
        self.assertEqual(parsed["duration_s"], 2700.0)
        self.assertEqual(parsed["sample_interval_s"], 60.0)
        self.assertEqual(parsed["fault_scale"], 0.25)
        self.assertEqual(parsed["workers"], 3)

        for bad_argv in (
            ["soak", "--link", "lan-tcp"],
            ["soak", "--workers", "1"],
            ["soak", "--workers", "4"],
            ["soak", "--fault-scale", "0"],
            ["soak", "--max-queue-size", "0"],
        ):
            with self.assertRaises(ValueError, msg="expected ValueError for %s" % bad_argv):
                endurance.validate_soak_args(ap.parse_args(bad_argv))

    def test_plan_soak_minute_and_faults_deterministic(self):
        a = endurance.plan_soak_minute(0, seed=42, load_scale=1.0, workspaces=True)
        b = endurance.plan_soak_minute(0, seed=42, load_scale=1.0, workspaces=True)
        c = endurance.plan_soak_minute(1, seed=42, load_scale=1.0, workspaces=True)
        self.assertEqual(a, b)
        self.assertNotEqual(a, c)
        self.assertEqual(len(a), 44)  # 30 + 5 + 5 + 2 + 1 + 1

        counts = {}
        for item in a:
            counts[item["kind"]] = counts.get(item["kind"], 0) + 1
            if item["kind"] == "new_input":
                self.assertGreaterEqual(item["size_bytes"], 10 * endurance.MIB)
                self.assertLessEqual(item["size_bytes"], 100 * endurance.MIB)
            if item["kind"] == "output":
                self.assertEqual(item["size_bytes"], 50 * endurance.MIB)
        self.assertEqual(
            counts,
            {"noop": 30, "new_input": 5, "reused_input": 5, "output": 2, "workspace_sync": 1, "cancel": 1},
        )

        no_ws = endurance.plan_soak_minute(0, seed=42, load_scale=1.0, workspaces=False)
        self.assertEqual(len(no_ws), 43)

        faults_full = endurance.plan_soak_faults(24 * 3600.0, fault_scale=1.0, n_workers=3)
        kinds_full = {f["kind"] for f in faults_full}
        self.assertEqual(kinds_full, {"worker_kill", "link_cut", "queue_burst", "master_restart"})

        faults_45m = endurance.plan_soak_faults(45 * 60.0, fault_scale=0.25, n_workers=3)
        kinds_45m = {}
        for f in faults_45m:
            kinds_45m[f["kind"]] = kinds_45m.get(f["kind"], 0) + 1
        self.assertGreaterEqual(kinds_45m.get("worker_kill", 0), 8)
        self.assertGreaterEqual(kinds_45m.get("link_cut", 0), 5)
        self.assertGreaterEqual(kinds_45m.get("queue_burst", 0), 2)
        self.assertGreaterEqual(kinds_45m.get("master_restart", 0), 1)

    def test_soak_ledger_retries_refusals_and_allowed_outcomes(self):
        self.assertTrue(endurance.is_queue_full_error("Task queue is full (64 queued or running tasks; wait, or raise --max-queue-size)"))
        self.assertFalse(endurance.is_queue_full_error("Failed to connect to Master: Connection refused"))
        self.assertFalse(endurance.is_queue_full_error("[harness] client timed out after 120.0 s"))
        self.assertEqual(endurance.classify_soak_submit_error("queue_burst", "Task queue is full (64 queued)"), "refusal")
        self.assertEqual(endurance.classify_soak_submit_error("queue_burst", "Connection refused", 1), "failure")
        self.assertEqual(endurance.classify_soak_submit_error("noop", "Task queue is full (64 queued)"), "failure")

        lg = endurance.TaskLedger()
        lg.record_submit("t-ok", expected_hash="h1", expected_outcome="ok", kind="new_input")
        lg.record_retry("t-ok", 2)
        lg.set_task_retries("t-ok", 1)  # idempotent max does not downgrade
        self.assertEqual(lg.audit()["retries_total"], 2)
        lg.set_task_retries("t-ok", 3)
        lg.record_result("t-ok", actual_hash="h1", outcome="ok", worker_id="w0")

        lg.record_submit("t-cancel", expected_outcome="cancelled", kind="cancel", allowed_outcomes=("cancelled",))
        lg.record_result("t-cancel", outcome="cancelled", worker_id="w1")
        lg.record_submit_refusal("queue_burst", "Task queue is full (capacity: 64)")

        audit = lg.audit()
        self.assertTrue(audit["ok"])
        self.assertEqual(audit["submitted"], 2)
        self.assertEqual(audit["completed"], 2)
        self.assertEqual(audit["retries_total"], 3)
        self.assertEqual(audit["retried_tasks"], 1)
        self.assertEqual(audit["refusals"], 1)
        self.assertEqual(audit["refusals_by_kind"], {"queue_burst": 1})
        self.assertEqual(audit["refusal_reason_counts"], {"Task queue is full (capacity: 64)": 1})
        self.assertEqual(audit["submit_failures_count"], 0)
        self.assertEqual(audit["by_kind"]["cancel"]["failed_check"], 0)

        # Any unexpected submit failure (e.g. connection refused, timeout rc=124) fails the ledger audit
        lg_bad = endurance.TaskLedger()
        lg_bad.record_submit("t-1", expected_outcome="ok", kind="noop")
        lg_bad.record_result("t-1", outcome="ok")
        lg_bad.record_submit_failure("noop", "Connection refused", rc=1)
        bad_audit = lg_bad.audit()
        self.assertFalse(bad_audit["ok"])
        self.assertEqual(bad_audit["submit_failures_count"], 1)
        self.assertEqual(bad_audit["submit_failures_by_kind"], {"noop": 1})

    def _make_recorded_soak(self, *, hours_24: bool = False):
        if hours_24:
            duration_s = 24 * 3600.0
            times = (
                [0.0]
                + [3600.0 + i * 300.0 for i in range(12)]
                + [82800.0 + i * 300.0 for i in range(12)]
            )
            base_probes = [{"t_s": 3600.0 + i * 95.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
            late_probes = [{"t_s": 82800.0 + i * 95.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
        else:
            duration_s = 2700.0
            times = (
                [0.0]
                + [420.0 + i * 70.0 for i in range(12)]
                + [1900.0 + i * 70.0 for i in range(12)]
            )
            base_probes = [{"t_s": 300.0 + i * 28.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
            late_probes = [{"t_s": 1520.0 + i * 32.0, "latency_ms": 20.0, "ok": True} for i in range(36)]

        samples = [
            {
                "t_s": t,
                "processes": {
                    "master": {"pid": 1001 if t < 43200.0 else 1002, "rss_bytes": 60 * endurance.MIB, "handles": 120},
                    "worker0": {"pid": 2001, "rss_bytes": 40 * endurance.MIB, "handles": 90},
                },
                "dirs": {
                    "blob_store_bytes": 100 * endurance.MIB,
                    "worker_cache_w0_bytes": 50 * endurance.MIB,
                },
            }
            for t in times
        ]
        probes = base_probes + late_probes
        lg = endurance.TaskLedger()
        tid1 = "11111111-1111-1111-1111-111111111111"
        lg.record_submit(tid1, expected_hash="abc", kind="new_input")
        lg.record_result(tid1, actual_hash="abc", outcome="ok")
        master_audit = endurance.audit_master_log_texts(
            ["INFO Task execution result received worker_id=w0 task_id=%s exit_code=0\n" % tid1],
            expected_task_ids=lg.submitted_task_ids(),
        )
        return {
            "ledger_audit": lg.audit(),
            "samples": samples,
            "probes": probes,
            "duration_s": duration_s,
            "blob_store_limit_bytes": 256 * endurance.MIB,
            "worker_cache_limit_bytes": 128 * endurance.MIB,
            "pinned_headroom_bytes": 64 * endurance.MIB,
            "worker_pinned_headroom_bytes": 64 * endurance.MIB,
            "idle_sandbox_entries": {"w0": ["cache", ".locks"], "w1": ["cache", ".locks"]},
            "tmp_leftovers": {"master_blobs_tmp": [], "w0_cache_tmp": [], "w0_locks": [], "w1_locks": []},
            "compactions": [{"before_bytes": 50000, "after_bytes": 24}],
            "leftover_pids": [],
            "leftover_task_trees": [],
            "idle_blob_store_bytes": 100 * endurance.MIB,
            "idle_worker_cache_bytes": {"worker_cache_w0_bytes": 50 * endurance.MIB},
            "master_audit": master_audit,
            "fault_plan": [],
            "faults_executed": [],
            "fault_errors": [],
        }

    def test_evaluate_soak_pass_checks_pass_and_fail_cases(self):
        # Clean 24-hour and clean 45-minute recorded inputs both pass D3 item 6 + fault check
        rec24 = self._make_recorded_soak(hours_24=True)
        res24 = endurance.evaluate_soak_pass_checks(**rec24)
        self.assertTrue(res24["all_passed"], res24)
        self.assertEqual(res24["checks"]["2_resource_plateau"]["mode"], "hour2_vs_last_hour")

        rec45 = self._make_recorded_soak(hours_24=False)
        res45 = endurance.evaluate_soak_pass_checks(**rec45)
        self.assertTrue(res45["all_passed"], res45)
        self.assertEqual(res45["checks"]["2_resource_plateau"]["mode"], "short_run_early_vs_late")

        # 1a) Master duplicate result evidence fails 1_accounting even if ledger recorded once
        bad1 = self._make_recorded_soak(hours_24=False)
        tid = "11111111-1111-1111-1111-111111111111"
        bad1["master_audit"] = endurance.audit_master_log_texts(
            [
                "INFO Task execution result received worker_id=w0 task_id=%s exit_code=0\n"
                "INFO Task execution result received worker_id=w1 task_id=%s exit_code=0\n" % (tid, tid)
            ],
            expected_task_ids={tid},
        )
        r1 = endurance.evaluate_soak_pass_checks(**bad1)
        self.assertFalse(r1["all_passed"])
        self.assertFalse(r1["checks"]["1_accounting"]["passed"])
        self.assertEqual(r1["checks"]["1_accounting"]["master_duplicate_executions"], 1)

        # 1b) unique_result_tasks != submitted fails 1_accounting
        bad1b = self._make_recorded_soak(hours_24=False)
        bad1b["master_audit"] = endurance.audit_master_log_texts([], expected_task_ids={tid})
        r1b = endurance.evaluate_soak_pass_checks(**bad1b)
        self.assertFalse(r1b["checks"]["1_accounting"]["passed"])
        self.assertFalse(r1b["all_passed"])

        # 1c) missing master evidence fails 1_accounting
        bad1c = self._make_recorded_soak(hours_24=False)
        bad1c["master_audit"] = None
        r1c = endurance.evaluate_soak_pass_checks(**bad1c)
        self.assertFalse(r1c["checks"]["1_accounting"]["passed"])

        # 2) Last-hour memory or handle drift fails 2_resource_plateau
        bad2 = self._make_recorded_soak(hours_24=True)
        for s in bad2["samples"]:
            if s["t_s"] >= 82800.0:
                s["processes"]["master"]["handles"] = 160
        r2 = endurance.evaluate_soak_pass_checks(**bad2)
        self.assertFalse(r2["checks"]["2_resource_plateau"]["passed"])

        # 3a) Non-shrinking journal fails 3_disk_and_journal
        bad3a = self._make_recorded_soak(hours_24=False)
        bad3a["compactions"] = [{"before_bytes": 50000, "after_bytes": 50000}]
        r3a = endurance.evaluate_soak_pass_checks(**bad3a)
        self.assertFalse(r3a["checks"]["3_disk_and_journal"]["journal_compaction_ok"])
        self.assertFalse(r3a["checks"]["3_disk_and_journal"]["passed"])

        # 3b) Leftover file/dir beside cache/ and .locks/ in idle sandbox or stray .lock fails 3_disk_and_journal
        bad3b = self._make_recorded_soak(hours_24=False)
        bad3b["idle_sandbox_entries"]["w0"] = ["cache", ".locks", "orphan-task-dir"]
        r3b = endurance.evaluate_soak_pass_checks(**bad3b)
        self.assertFalse(r3b["checks"]["3_disk_and_journal"]["sandbox_ok"])
        self.assertFalse(r3b["checks"]["3_disk_and_journal"]["passed"])

        bad3c = self._make_recorded_soak(hours_24=False)
        bad3c["tmp_leftovers"]["w0_locks"] = ["stray.lock"]
        r3c = endurance.evaluate_soak_pass_checks(**bad3c)
        self.assertFalse(r3c["checks"]["3_disk_and_journal"]["sandbox_ok"])
        self.assertFalse(r3c["checks"]["3_disk_and_journal"]["passed"])

        # 3d) Mid-run worker cache exceeding limit + pinned headroom fails 3_disk_and_journal
        bad3d = self._make_recorded_soak(hours_24=False)
        bad3d["samples"][4]["dirs"]["worker_cache_w0_bytes"] = 200 * endurance.MIB  # > 128 + 64 MiB
        r3d = endurance.evaluate_soak_pass_checks(**bad3d)
        self.assertFalse(r3d["checks"]["3_disk_and_journal"]["worker_cache_peak_ok"])
        self.assertFalse(r3d["checks"]["3_disk_and_journal"]["passed"])

        # 4) Probe p90 > max(1.5x, 100 ms floor) fails 4_probe_p99; fault-window probe is excluded
        bad4 = self._make_recorded_soak(hours_24=False)
        bad4["fault_plan"] = [{"kind": "queue_burst", "seq": 0, "worker_index": None, "at_s": 1360.0, "down_s": 0.0}]
        bad4["faults_executed"] = [{"kind": "queue_burst", "seq": 0, "worker_index": None, "t_s": 1360.0, "end_s": 1365.0, "ok": True}]
        # Huge spike during fault window at t=1362 is excluded without hiding late slowdown > 100 ms floor
        bad4["probes"].append({"t_s": 1362.0, "latency_ms": 11098.0, "ok": True})
        for offset in (0.0, 30.0, 60.0, 90.0, 120.0):
            bad4["probes"].append({"t_s": 2400.0 + offset, "latency_ms": 200.0, "ok": True})
        r4 = endurance.evaluate_soak_pass_checks(**bad4)
        self.assertEqual(r4["checks"]["4_probe_p99"]["excluded_fault_probes"], 1)
        self.assertFalse(r4["checks"]["4_probe_p99"]["passed"])

        # 4b) Too few probes in a window (< 30) fails 4_probe_p99 with insufficient_probes_per_window
        bad4b = self._make_recorded_soak(hours_24=False)
        bad4b["probes"] = bad4b["probes"][:12] + bad4b["probes"][-36:]
        r4b = endurance.evaluate_soak_pass_checks(**bad4b)
        self.assertFalse(r4b["checks"]["4_probe_p99"]["passed"])
        self.assertEqual(r4b["checks"]["4_probe_p99"]["reason"], "insufficient_probes_per_window")

        # 5) Leftover PID or escaped task process tree fails 5_clean_stop
        bad5 = self._make_recorded_soak(hours_24=False)
        bad5["leftover_pids"] = [999999]
        r5 = endurance.evaluate_soak_pass_checks(**bad5)
        self.assertFalse(r5["checks"]["5_clean_stop"]["passed"])
        self.assertFalse(r5["all_passed"])

        bad5b = self._make_recorded_soak(hours_24=False)
        bad5b["leftover_task_trees"] = [{"pid": 55555, "ppid": 2001, "reason": "descendant_of_started_pid", "cmd": "python"}]
        r5b = endurance.evaluate_soak_pass_checks(**bad5b)
        self.assertFalse(r5b["checks"]["5_clean_stop"]["passed"])
        self.assertFalse(r5b["all_passed"])

        # 6) Missing or errored fault fails 6_fault_injection
        bad6 = self._make_recorded_soak(hours_24=False)
        bad6["fault_plan"] = [{"kind": "worker_kill", "seq": 0, "worker_index": 0, "at_s": 300.0, "down_s": 15.0}]
        bad6["faults_executed"] = []
        bad6["fault_errors"] = [{"kind": "worker_kill", "seq": 0, "error": "kill failed"}]
        r6 = endurance.evaluate_soak_pass_checks(**bad6)
        self.assertFalse(r6["checks"]["6_fault_injection"]["passed"])
        self.assertFalse(r6["all_passed"])

    def test_audit_master_log_texts_ansi_real_info_lines_and_task_api_retries(self):
        # INFO-only logs parse real Rust messages and explicitly mark debug stale/late as unmeasured
        t_a = "aaaaaaaa-1111-2222-3333-444444444444"
        t_b = "bbbbbbbb-1111-2222-3333-444444444444"
        gen0_info = "\n".join(
            [
                "\x1b[32mINFO\x1b[0m Task execution result received \x1b[2mworker_id=\x1b[0mw0 \x1b[2mtask_id=\x1b[0m%s exit_code=0" % t_a,
                "\x1b[33mWARN\x1b[0m Worker disconnected; executing failover sweep worker_id=w0",
                "\x1b[32mINFO\x1b[0m Re-enqueued orphaned tasks for reassignment worker_id=w0 count=1 tasks=[TaskId(%s)]" % t_a,
                "\x1b[32mINFO\x1b[0m Reaper triggered task failover reassignment count=2",
                "\x1b[32mINFO\x1b[0m \x1b[2mtask_id=\x1b[0m%s Task execution result received exit_code=0" % t_a,
            ]
        )
        gen1_info = "\x1b[32mINFO\x1b[0m Task execution result received task_id=%s exit_code=0\n" % t_b
        audit = endurance.audit_master_log_texts([gen0_info, gen1_info], expected_task_ids={t_a, t_b})
        self.assertEqual(audit["master_generations"], 2)
        self.assertEqual(audit["result_messages_logged"], 3)
        self.assertEqual(audit["unique_result_tasks"], 2)
        self.assertEqual(audit["multi_result_tasks"], {t_a: 2})
        self.assertEqual(audit["failover_sweeps"], 1)
        self.assertEqual(audit["orphan_requeues"], 1)
        self.assertEqual(audit["reaper_failovers"], 2)
        self.assertEqual(audit["requeues_logged"], 3)
        self.assertEqual(audit["requeued_task_ids"], [t_a])
        self.assertFalse(audit["stale_late_results_measured"])
        self.assertIsNone(audit["stale_results_ignored"])
        self.assertIsNone(audit["late_results_ignored"])
        self.assertEqual(audit["missing_from_master_results"], [])
        self.assertEqual(audit["untracked_master_results"], [])

        # When DEBUG lines are present, stale/late ignored counters are measured
        dbg = "\n".join(
            [
                "DEBUG Ignored result from a worker/session that does not own the task",
                "DEBUG Ignoring result for terminal task",
            ]
        )
        dbg_audit = endurance.audit_master_log_texts([dbg])
        self.assertTrue(dbg_audit["stale_late_results_measured"])
        self.assertEqual(dbg_audit["stale_results_ignored"], 1)
        self.assertEqual(dbg_audit["late_results_ignored"], 1)

        # /api/tasks telemetry feeds TaskLedger.retries_total
        lg = endurance.TaskLedger()
        lg.record_submit(t_a, expected_outcome="ok")
        lg.record_result(t_a, outcome="ok")
        stats = endurance.apply_master_task_retries_to_ledger(
            lg,
            {t_a: {"retry_count": 2, "failover_count": 2, "evacuation_count": 0}, t_b: {"retry_count": 0, "failover_count": 0, "evacuation_count": 0}},
        )
        self.assertEqual(stats["source"], "master_task_api")
        self.assertEqual(stats["retries_total"], 2)
        self.assertEqual(lg.audit()["retries_total"], 2)
        self.assertEqual(lg.audit()["retried_tasks"], 1)

    def test_process_lifetimes_and_leftover_process_tree_detection(self):
        samples = [
            {"t_s": 0.0, "processes": {"master": {"pid": 100, "rss_bytes": 20 * endurance.MIB, "handles": 150}}},
            {"t_s": 60.0, "processes": {"master": {"pid": 100, "rss_bytes": 28 * endurance.MIB, "handles": 160}}},
            {"t_s": 120.0, "processes": {"master": {"pid": 200, "rss_bytes": 18 * endurance.MIB, "handles": 140}}},
            {"t_s": 180.0, "processes": {"master": {"pid": 200, "rss_bytes": 30 * endurance.MIB, "handles": 155}}},
        ]
        lifetimes = endurance.summarize_process_lifetimes(samples)
        self.assertEqual(len(lifetimes["master"]), 2)
        self.assertEqual(lifetimes["master"][0]["pid"], 100)
        self.assertEqual(lifetimes["master"][0]["rss_delta_bytes"], 8 * endurance.MIB)
        self.assertEqual(lifetimes["master"][1]["pid"], 200)
        self.assertEqual(lifetimes["master"][1]["rss_delta_bytes"], 12 * endurance.MIB)

        proc_table = [
            {"pid": 5000, "ppid": 2001, "cmd": "python.exe sleep.py", "created_epoch": 1050.0},
            {"pid": 5001, "ppid": 5000, "cmd": "subworker.exe", "created_epoch": 1051.0},
            {"pid": 5002, "ppid": 999, "cmd": r"python.exe C:\ox_tmp\soak\run1\worker.py", "created_epoch": 1052.0},
            {"pid": 6000, "ppid": 2001, "cmd": "unrelated-reused-pid.exe", "created_epoch": 500.0},
            {"pid": 7000, "ppid": 1, "cmd": "oxideswarm.exe usb-trial-worker", "created_epoch": 100.0},
        ]
        leftovers = endurance.find_leftover_process_trees(
            proc_table,
            root_pids={2001},
            workdir=r"C:\ox_tmp\soak\run1",
            ignore_pids={99999},
            min_created_epoch=1000.0,
        )
        self.assertEqual([x["pid"] for x in leftovers], [5000, 5001, 5002])

        # With per-PID lifetime windows: OS PID reuse after an exited client/worker does NOT false-positive,
        # while a real task child spawned BEFORE worker exit IS still caught alongside un-exited roots.
        reused_table = [
            {"pid": 3001, "ppid": 1, "cmd": "chrome.exe", "created_epoch": 2000.0},
            {"pid": 3002, "ppid": 3001, "cmd": "chrome-helper.exe", "created_epoch": 2001.0},
            {"pid": 4001, "ppid": 1, "cmd": "unrelated-reused-after-worker-kill.exe", "created_epoch": 2500.0},
            {"pid": 4002, "ppid": 4001, "cmd": "sleep-escaped-during-worker-life.exe", "created_epoch": 1400.0},
            {"pid": 4003, "ppid": 4002, "cmd": "grandchild.exe", "created_epoch": 1401.0},
            {"pid": 4004, "ppid": 4001, "cmd": "unrelated-child-after-reuse.exe", "created_epoch": 2505.0},
            {"pid": 5005, "ppid": 1, "cmd": "oxideswarm.exe still-alive", "created_epoch": 1200.0},
        ]
        pid_windows = {
            3001: [{"start_epoch": 1100.0, "end_epoch": 1101.0}],  # exited client, later reused by Chrome
            4001: [{"start_epoch": 1000.0, "end_epoch": 1500.0}],  # killed worker whose child 4002 escaped at 1400s
            5005: [{"start_epoch": 1200.0, "end_epoch": None}],    # worker never exited cleanly
        }
        windowed = endurance.find_leftover_process_trees(
            reused_table,
            pid_windows.keys(),
            workdir=r"C:\ox_tmp\soak\run1",
            ignore_pids={99999},
            min_created_epoch=1000.0,
            root_pid_windows=pid_windows,
        )
        self.assertEqual([x["pid"] for x in windowed], [4002, 4003, 5005])

        posix_table = [
            {"pid": 8001, "ppid": 1, "cmd": "python3 /tmp/ox_soak/run1/worker.py", "created_epoch": 1050.0},
            {"pid": 8002, "ppid": 1, "cmd": r"python3 /tmp/ox_soak\run1\child.py", "created_epoch": 1051.0},
            {"pid": 8003, "ppid": 1, "cmd": "python3 /tmp/ox_soak/other/worker.py", "created_epoch": 1052.0},
            {"pid": 8004, "ppid": 1, "cmd": "python3 /TMP/OX_SOAK/RUN1/worker.py", "created_epoch": 1053.0},
        ]
        posix_leftovers = endurance.find_leftover_process_trees(
            posix_table,
            root_pids=set(),
            workdir="/tmp/ox_soak/run1",
            ignore_pids=set(),
            min_created_epoch=1000.0,
        )
        expected_posix = [8001, 8002, 8004] if endurance.IS_WINDOWS else [8001, 8002]
        self.assertEqual([x["pid"] for x in posix_leftovers], expected_posix)

        with mock.patch.object(endurance, "IS_WINDOWS", False):
            posix_mode_win_wd = endurance.find_leftover_process_trees(
                proc_table,
                root_pids={2001},
                workdir=r"C:\ox_tmp\soak\run1",
                ignore_pids={99999},
                min_created_epoch=1000.0,
            )
            self.assertEqual([x["pid"] for x in posix_mode_win_wd], [5000, 5001, 5002])
            posix_mode_posix_wd = endurance.find_leftover_process_trees(
                posix_table,
                root_pids=set(),
                workdir="/tmp/ox_soak/run1",
                ignore_pids=set(),
                min_created_epoch=1000.0,
            )
            self.assertEqual([x["pid"] for x in posix_mode_posix_wd], [8001, 8002])

        with mock.patch.object(endurance, "IS_WINDOWS", True):
            win_mode_posix_wd = endurance.find_leftover_process_trees(
                posix_table,
                root_pids=set(),
                workdir="/tmp/ox_soak/run1",
                ignore_pids=set(),
                min_created_epoch=1000.0,
            )
            self.assertEqual([x["pid"] for x in win_mode_posix_wd], [8001, 8002, 8004])

    @unittest.skipIf(os.name == "nt", "POSIX mode bits")
    def test_soak_cluster_creates_0700_dirs_under_0022_umask(self):
        old_umask = os.umask(0o022)
        try:
            with tempfile.TemporaryDirectory(prefix="ox_t90_") as td:
                workdir = os.path.join(td, "cluster")
                fake_proc = mock.MagicMock()
                fake_proc.pid = 424242
                fake_proc.poll.return_value = None
                cluster = endurance.SoakCluster(
                    "/usr/bin/true",
                    workdir,
                    workers=2,
                    workspaces=True,
                )
                os.makedirs(cluster.workspace_dirs[1], mode=0o755, exist_ok=True)
                os.chmod(cluster.workspace_dirs[1], 0o755)
                with (
                    mock.patch.object(cluster, "current_master_addr", return_value="127.0.0.1:8088"),
                    mock.patch.object(cluster, "_spawn_role_proc", return_value=(fake_proc, mock.MagicMock())),
                ):
                    cluster._start_worker_locked(0)
                    cluster._start_worker_locked(1)
                for path in (
                    cluster.workdir,
                    cluster.sandbox_dirs[0],
                    cluster.workspace_dirs[0],
                    cluster.sandbox_dirs[1],
                    cluster.workspace_dirs[1],
                ):
                    mode = stat.S_IMODE(os.stat(path).st_mode)
                    self.assertEqual(mode, 0o700, "expected 0o700 on %s, got %s" % (path, oct(mode)))
        finally:
            os.umask(old_umask)

    def test_endurance_no_duplicate_top_level_defs_and_soak_cluster_contract(self):
        with open(SCRIPT, "r", encoding="utf-8") as fh:
            tree = ast.parse(fh.read(), filename=SCRIPT)

        top_defs: dict[str, list[int]] = {}
        classes: dict[str, ast.ClassDef] = {}
        funcs: dict[str, ast.FunctionDef] = {}
        for node in tree.body:
            if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef, ast.ClassDef)):
                top_defs.setdefault(node.name, []).append(node.lineno)
                if isinstance(node, ast.ClassDef):
                    classes[node.name] = node
                    method_defs: dict[str, list[int]] = {}
                    for child in node.body:
                        if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                            method_defs.setdefault(child.name, []).append(child.lineno)
                    dups = {m: ls for m, ls in method_defs.items() if len(ls) > 1}
                    self.assertEqual(dups, {}, f"duplicate methods in {node.name}: {dups}")
                elif isinstance(node, ast.FunctionDef):
                    funcs[node.name] = node

        dup_top = {name: lines for name, lines in top_defs.items() if len(lines) > 1}
        self.assertEqual(dup_top, {}, f"duplicate top-level definitions in endurance.py: {dup_top}")

        def collect_attrs(cls_name: str) -> set[str]:
            cls_node = classes[cls_name]
            attrs: set[str] = set()
            for child in cls_node.body:
                if isinstance(child, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    attrs.add(child.name)
                    for sub in ast.walk(child):
                        if (
                            isinstance(sub, ast.Attribute)
                            and isinstance(sub.value, ast.Name)
                            and sub.value.id == "self"
                            and isinstance(sub.ctx, ast.Store)
                        ):
                            attrs.add(sub.attr)
            for base in cls_node.bases:
                if isinstance(base, ast.Name) and base.id in classes:
                    attrs |= collect_attrs(base.id)
            return attrs

        soak_attrs = collect_attrs("SoakCluster")
        # `run_soak` checks these optional RemoteSoakCluster hooks via `hasattr(cluster, ...)`.
        hasattr_guarded = {
            "expected_sample_roles",
            "missing_remote_shutdowns",
            "remote_evidence_errors",
        }
        used_on_cluster: set[str] = set()
        for fn_name in (
            "run_soak",
            "_wait_for_soak_result",
            "_run_async_soak_task",
            "_run_cancel_soak_task",
            "_run_output_soak_task",
        ):
            fn_node = funcs[fn_name]
            for sub in ast.walk(fn_node):
                if (
                    isinstance(sub, ast.Attribute)
                    and isinstance(sub.value, ast.Name)
                    and sub.value.id == "cluster"
                ):
                    used_on_cluster.add(sub.attr)
        missing = sorted((used_on_cluster - hasattr_guarded) - soak_attrs)
        self.assertEqual(missing, [], f"SoakCluster missing attributes called by run_soak: {missing}")
        self.assertTrue(hasattr(endurance.SoakCluster, "leftover_pids"))
        self.assertFalse(hasattr(endurance.RemoteEnduranceCluster, "leftover_pids"))

        with tempfile.TemporaryDirectory(prefix="ox_t100_") as td:
            cluster = endurance.SoakCluster("/usr/bin/true", os.path.join(td, "cluster"), workers=2)
            live_master = mock.MagicMock()
            live_master.pid = 2001
            live_master.poll.return_value = None
            dead_worker = mock.MagicMock()
            dead_worker.pid = 2002
            dead_worker.poll.return_value = 0
            live_worker = mock.MagicMock()
            live_worker.pid = 2003
            live_worker.poll.return_value = None
            live_client = mock.MagicMock()
            live_client.pid = 2004
            live_client.poll.return_value = None
            cluster._unclean_pids = [2003, 2000]
            cluster._master_entry = (None, live_master)
            cluster._worker_entries = {0: (dead_worker, mock.MagicMock()), 1: (live_worker, mock.MagicMock())}
            cluster._tracked_clients = [live_client]
            self.assertEqual(cluster.leftover_pids(), [2000, 2001, 2003, 2004])

    def test_soak_probe_p99_shared_runner_hardening_test102(self):
        # 1) Too few probes (e.g. 14 baseline / 16 late from 60 s cadence in CI run 45821686282) is refused for p99
        base_ci_lats = [
            33.745, 30.636, 30.363, 30.614, 31.009, 71.816, 33.396,
            32.195, 32.574, 31.667, 32.752, 33.693, 31.388, 37.864,
        ]
        late_ci_lats = [
            32.954, 32.425, 369.801, 33.455, 32.134, 32.500, 29.929, 31.346,
            31.215, 110.443, 29.476, 28.510, 28.688, 24.592, 26.115, 28.040,
        ]
        ci_probes = (
            [{"t_s": 360.0 + i * 70.0, "latency_ms": lat, "ok": True} for i, lat in enumerate(base_ci_lats)]
            + [{"t_s": 1560.0 + i * 70.0, "latency_ms": lat, "ok": True} for i, lat in enumerate(late_ci_lats)]
        )
        low_res = endurance.check_soak_probe_p99(ci_probes, 2700.0)
        self.assertFalse(low_res["passed"])
        self.assertEqual(low_res["reason"], "insufficient_probes_per_window")
        self.assertEqual(low_res["min_samples_required"], 30)

        # 2) Even with explicit low min_samples_per_window, the raw 14/16-sample 45821686282 record
        #    passes under p90 (late_p90_ms=71.949 <= 100.0) while retaining diagnostic late_p99_ms=330.897.
        ci_eval = endurance.check_soak_probe_p99(ci_probes, 2700.0, min_samples_per_window=10)
        self.assertTrue(ci_eval["passed"], ci_eval)
        self.assertEqual(ci_eval["metric"], "p90")
        self.assertEqual(ci_eval["floor_ms"], 100.0)
        self.assertEqual(ci_eval["limit_ms"], 100.0)
        self.assertEqual(ci_eval["late_p90_ms"], 71.949)
        self.assertEqual(ci_eval["late_p99_ms"], 330.897)
        self.assertTrue(ci_eval["p99_ceiling_ok"])

        # 3) Coordinator regression test: a uniform late-window shift from ~30 ms to ~200 ms (or ~110 ms) MUST fail
        base_uniform = [{"t_s": 300.0 + i * 8.0, "latency_ms": 30.0, "ok": True} for i in range(120)]
        late_200 = [{"t_s": 1500.0 + i * 8.0, "latency_ms": 200.0, "ok": True} for i in range(120)]
        res_200 = endurance.check_soak_probe_p99(base_uniform + late_200, 2700.0)
        self.assertFalse(res_200["passed"], res_200)
        self.assertEqual(res_200["floor_ms"], 100.0)
        self.assertEqual(res_200["limit_ms"], 100.0)
        self.assertEqual(res_200["late_p90_ms"], 200.0)
        self.assertEqual(res_200["late_p99_ms"], 200.0)

        late_110 = [{"t_s": 1500.0 + i * 8.0, "latency_ms": 110.0, "ok": True} for i in range(120)]
        res_110 = endurance.check_soak_probe_p99(base_uniform + late_110, 2700.0)
        self.assertFalse(res_110["passed"], res_110)

        # 4) Higher cadence (~160 clean probes/window at 6 s across 45 m) under p90 absorbs isolated
        #    shared-runner outliers (369.801 ms + 110.443 ms -> late_p90_ms < 100 ms), while catching
        #    a sustained >= 12% regression (15 of 120 late probes at 200 ms).
        base_160 = [{"t_s": 280.0 + i * 6.5, "latency_ms": 32.0, "ok": True} for i in range(160)]
        late_ci_cadence = [{"t_s": 1500.0 + i * 7.0, "latency_ms": 31.5, "ok": True} for i in range(160)]
        late_ci_cadence[40]["latency_ms"] = 369.801
        late_ci_cadence[90]["latency_ms"] = 110.443
        res_1 = endurance.check_soak_probe_p99(base_160 + late_ci_cadence, 2700.0)
        self.assertTrue(res_1["passed"], res_1)
        self.assertEqual(res_1["floor_ms"], 100.0)
        self.assertLess(res_1["late_p90_ms"], 100.0)

        late_sustained = [{"t_s": 1500.0 + i * 8.0, "latency_ms": 32.0, "ok": True} for i in range(120)]
        for idx in range(10, 120, 8):  # 14..15 samples (14 samples >= 12%)
            late_sustained[idx]["latency_ms"] = 200.0
        res_sust = endurance.check_soak_probe_p99(base_uniform + late_sustained, 2700.0)
        self.assertFalse(res_sust["passed"], res_sust)
        self.assertEqual(res_sust["late_p90_ms"], 200.0)

        # 4b) Default 5 s pre-fault + 30 s post-fault pads exclude fault-boundary tails
        faults = [{"kind": "worker_kill", "seq": 0, "worker_index": 0, "t_s": 1600.0, "end_s": 1615.0, "ok": True}]
        base_35 = [{"t_s": 300.0 + i * 25.0, "latency_ms": 30.0, "ok": True} for i in range(35)]
        late_clean = [{"t_s": 1660.0 + i * 25.0, "latency_ms": 30.0, "ok": True} for i in range(35)]
        within_pad_spikes = [
            {"t_s": 1597.0, "latency_ms": 950.0, "ok": True},  # 3 s before t_s -> excluded under 5 s pre-pad
            {"t_s": 1635.0, "latency_ms": 950.0, "ok": True},  # 20 s after end_s -> excluded under 30 s post-pad
            {"t_s": 1636.0, "latency_ms": 950.0, "ok": True},
        ]
        tail_res = endurance.check_soak_probe_p99(base_35 + late_clean + within_pad_spikes, 2700.0, faults=faults)
        self.assertEqual(tail_res["fault_pre_pad_s"], 5.0)
        self.assertEqual(tail_res["fault_pad_s"], 30.0)
        self.assertEqual(tail_res["excluded_fault_probes"], 3)
        self.assertTrue(tail_res["passed"], tail_res)

        beyond_pad_spikes = [
            {"t_s": 1590.0, "latency_ms": 950.0, "ok": True},  # 10 s before t_s -> NOT excluded
            {"t_s": 1650.0, "latency_ms": 950.0, "ok": True},  # 35 s after end_s -> NOT excluded
            {"t_s": 1651.0, "latency_ms": 950.0, "ok": True},
            {"t_s": 1652.0, "latency_ms": 950.0, "ok": True},
            {"t_s": 1653.0, "latency_ms": 950.0, "ok": True},
        ]
        beyond_res = endurance.check_soak_probe_p99(base_35 + late_clean + beyond_pad_spikes, 2700.0, faults=faults)
        self.assertEqual(beyond_res["excluded_fault_probes"], 0)
        self.assertFalse(beyond_res["passed"])

        self.assertEqual(endurance.soak_fault_pad_seconds(1.0), 30.0)
        self.assertEqual(endurance.soak_fault_pad_seconds(0.25), 30.0)
        self.assertEqual(endurance.soak_fault_pad_seconds(0.03), 5.0)
        self.assertEqual(endurance.soak_pre_fault_pad_seconds(1.0), 5.0)
        self.assertEqual(endurance.soak_pre_fault_pad_seconds(0.25), 5.0)
        self.assertEqual(endurance.soak_pre_fault_pad_seconds(0.03), 1.0)

        # 5) Decoupled --probe-interval validation
        ap = endurance.build_parser()
        p_default = endurance.validate_soak_args(ap.parse_args(["soak", "--duration", "45m", "--fault-scale", "0.25"]))
        self.assertEqual(p_default["sample_interval_s"], 60.0)
        self.assertEqual(p_default["probe_interval_s"], 6.0)
        p_fast_sample = endurance.validate_soak_args(ap.parse_args(["soak", "--sample-interval", "1s"]))
        self.assertEqual(p_fast_sample["probe_interval_s"], 1.0)
        p_explicit = endurance.validate_soak_args(ap.parse_args(["soak", "--sample-interval", "60s", "--probe-interval", "15s"]))
        self.assertEqual(p_explicit["probe_interval_s"], 15.0)
        with self.assertRaises(ValueError):
            endurance.validate_soak_args(ap.parse_args(["soak", "--probe-interval", "0"]))


    def test_soak_probe_p99_isolated_spikes_replay_45975322901_test103(self):
        """TEST-103: CI run 45975322901 (ubuntu-latest, 45 m) had stable ~28 ms median with isolated runner spikes."""
        faults = [
            {'kind': 'worker_kill', 'seq': 0, 't_s': 300.05, 'end_s': 315.21, 'worker_index': 0, 'down_s': 15.0, 'ok': True},
            {'kind': 'link_cut', 'seq': 0, 't_s': 450.21, 'end_s': 457.71, 'worker_index': 0, 'pause_s': 7.5, 'ok': True},
            {'kind': 'worker_kill', 'seq': 1, 't_s': 600.09, 'end_s': 615.25, 'worker_index': 1, 'down_s': 15.0, 'ok': True},
            {'kind': 'link_cut', 'seq': 1, 't_s': 900.13, 'end_s': 907.63, 'worker_index': 1, 'pause_s': 7.5, 'ok': True},
            {'kind': 'worker_kill', 'seq': 2, 't_s': 900.13, 'end_s': 915.3, 'worker_index': 2, 'down_s': 15.0, 'ok': True},
            {'kind': 'queue_burst', 'seq': 0, 't_s': 900.13, 'end_s': 946.03, 'worker_index': None, 'ok': True},
            {'kind': 'worker_kill', 'seq': 3, 't_s': 1200.18, 'end_s': 1215.34, 'worker_index': 0, 'down_s': 15.0, 'ok': True},
            {'kind': 'link_cut', 'seq': 2, 't_s': 1350.33, 'end_s': 1357.83, 'worker_index': 2, 'pause_s': 7.5, 'ok': True},
            {'kind': 'worker_kill', 'seq': 4, 't_s': 1500.22, 'end_s': 1515.38, 'worker_index': 1, 'down_s': 15.0, 'ok': True},
            {'kind': 'link_cut', 'seq': 3, 't_s': 1800.01, 'end_s': 1807.51, 'worker_index': 0, 'pause_s': 7.5, 'ok': True},
            {'kind': 'master_restart', 'seq': 0, 't_s': 1800.01, 'end_s': 1814.82, 'worker_index': None, 'ok': True},
            {'kind': 'worker_kill', 'seq': 5, 't_s': 1800.01, 'end_s': 1815.2, 'worker_index': 2, 'down_s': 15.0, 'ok': True},
            {'kind': 'queue_burst', 'seq': 1, 't_s': 1814.82, 'end_s': 1850.87, 'worker_index': None, 'ok': True},
            {'kind': 'worker_kill', 'seq': 6, 't_s': 2100.05, 'end_s': 2115.21, 'worker_index': 0, 'down_s': 15.0, 'ok': True},
            {'kind': 'link_cut', 'seq': 4, 't_s': 2250.45, 'end_s': 2257.95, 'worker_index': 1, 'pause_s': 7.5, 'ok': True},
            {'kind': 'worker_kill', 'seq': 7, 't_s': 2400.08, 'end_s': 2415.25, 'worker_index': 1, 'down_s': 15.0, 'ok': True},
        ]
        probe_pairs = [
            (0.0, 25.369), (6.03, 130.466), (12.16, 35.014), (18.19, 26.642), (24.22, 26.11), (30.25, 32.158),
            (36.28, 25.899), (42.31, 28.97), (48.34, 28.876), (54.36, 29.241), (60.39, 29.633), (66.42, 29.055),
            (72.45, 28.249), (78.48, 28.908), (84.51, 27.894), (90.54, 28.387), (96.57, 47.174), (102.61, 27.592),
            (108.64, 28.02), (114.67, 27.678), (120.7, 26.45), (126.72, 27.207), (132.75, 28.211), (138.78, 26.224),
            (144.81, 27.434), (150.83, 32.623), (156.87, 30.993), (162.9, 31.851), (168.93, 27.53), (174.96, 27.806),
            (180.99, 30.31), (187.02, 42.977), (193.06, 36.039), (199.1, 27.974), (205.12, 28.874), (211.15, 27.325),
            (217.18, 26.454), (223.21, 29.596), (229.24, 29.221), (235.27, 29.888), (241.3, 26.421), (247.32, 29.536),
            (253.35, 42.942), (259.39, 30.001), (265.43, 30.675), (271.46, 29.758), (277.49, 31.04), (283.52, 28.81),
            (289.55, 31.495), (295.58, 29.585), (301.61, 31.117), (307.64, 33.334), (313.67, 30.868), (319.7, 28.157),
            (325.73, 27.387), (331.76, 26.559), (337.79, 33.711), (343.82, 27.35), (349.85, 30.155), (355.88, 29.786),
            (361.91, 27.966), (367.94, 32.525), (373.97, 26.145), (379.99, 28.766), (386.02, 27.658), (392.05, 30.553),
            (398.08, 56.34), (404.14, 27.484), (410.17, 26.685), (416.19, 30.379), (422.22, 36.486), (428.26, 26.689),
            (434.29, 28.223), (440.32, 29.528), (446.35, 28.86), (452.37, 27.427), (458.4, 26.235), (464.43, 25.476),
            (470.45, 25.574), (476.48, 28.456), (482.51, 25.181), (488.53, 25.233), (494.56, 27.919), (500.59, 28.12),
            (506.62, 27.85), (512.64, 26.511), (518.67, 26.126), (524.7, 26.45), (530.72, 29.452), (536.75, 28.707),
            (542.78, 26.1), (548.81, 31.549), (554.84, 25.701), (560.87, 25.886), (566.89, 27.7), (572.92, 53.393),
            (578.97, 29.108), (585.0, 28.391), (591.03, 26.612), (597.06, 29.153), (603.09, 30.651), (609.12, 28.302),
            (615.15, 23.877), (621.17, 28.187), (627.2, 26.089), (633.22, 26.354), (639.25, 26.009), (645.28, 25.192),
            (651.3, 25.419), (657.33, 25.52), (663.35, 27.833), (669.38, 22.164), (675.4, 25.563), (681.43, 93.064),
            (687.52, 25.374), (693.55, 26.413), (699.57, 26.392), (705.6, 26.967), (711.63, 26.383), (717.65, 27.594),
            (723.68, 26.922), (729.71, 154.197), (735.86, 27.136), (741.89, 27.4), (747.92, 28.473), (753.95, 25.994),
            (759.97, 196.724), (766.17, 26.127), (772.2, 26.932), (778.22, 27.448), (784.25, 27.219), (790.28, 27.081),
            (796.31, 26.706), (802.33, 26.066), (808.36, 26.053), (814.38, 29.509), (820.41, 26.707), (826.44, 26.676),
            (832.47, 27.188), (838.5, 27.99), (844.52, 26.83), (850.55, 50.323), (856.6, 27.027), (862.63, 26.991),
            (868.66, 28.03), (874.68, 31.489), (880.71, 23.143), (886.74, 26.77), (892.77, 26.786), (898.79, 26.381),
            (904.82, 15458.831), (926.28, 5684.605), (937.96, 4172.365), (948.13, 26.855), (954.16, 28.634), (960.19, 26.665),
            (966.22, 26.439), (972.24, 27.15), (978.27, 28.415), (984.3, 28.027), (990.33, 44.273), (996.37, 32.569),
            (1002.41, 28.966), (1008.44, 30.036), (1014.47, 36.348), (1020.5, 27.963), (1026.53, 26.3), (1032.56, 26.594),
            (1038.58, 32.594), (1044.62, 27.354), (1050.64, 32.195), (1056.68, 27.711), (1062.7, 27.989), (1068.73, 32.058),
            (1074.76, 28.048), (1080.79, 26.453), (1086.82, 26.781), (1092.85, 27.449), (1098.87, 27.924), (1104.9, 27.645),
            (1110.93, 27.551), (1116.96, 26.911), (1122.98, 32.678), (1129.02, 27.3), (1135.04, 28.674), (1141.07, 26.718),
            (1147.1, 26.987), (1153.13, 27.188), (1159.15, 27.962), (1165.18, 26.451), (1171.21, 29.071), (1177.24, 26.724),
            (1183.27, 38.932), (1189.3, 34.901), (1195.34, 27.843), (1201.37, 25.477), (1207.39, 26.385), (1213.42, 26.178),
            (1219.45, 28.521), (1225.47, 25.756), (1231.5, 21.604), (1237.52, 27.577), (1243.55, 26.503), (1249.58, 28.384),
            (1255.6, 29.127), (1261.63, 29.171), (1267.66, 28.059), (1273.69, 27.644), (1279.72, 27.473), (1285.75, 26.261),
            (1291.77, 26.846), (1297.8, 27.052), (1303.83, 27.761), (1309.86, 27.013), (1315.88, 33.973), (1321.92, 27.957),
            (1327.94, 31.33), (1333.98, 28.241), (1340.0, 27.407), (1346.03, 27.148), (1352.06, 27.008), (1358.09, 30.68),
            (1364.12, 27.105), (1370.14, 27.811), (1376.17, 29.794), (1382.2, 28.619), (1388.23, 27.318), (1394.26, 32.354),
            (1400.29, 188.969), (1406.48, 33.369), (1412.52, 27.972), (1418.55, 28.606), (1424.57, 27.279), (1430.6, 28.474),
            (1436.63, 30.262), (1442.66, 27.21), (1448.69, 28.632), (1454.72, 38.534), (1460.75, 28.108), (1466.78, 34.298),
            (1472.82, 33.489), (1478.85, 155.548), (1485.01, 26.798), (1491.03, 28.045), (1497.06, 30.317), (1503.09, 26.443),
            (1509.12, 28.177), (1515.15, 27.07), (1521.17, 24.27), (1527.2, 27.446), (1533.23, 24.308), (1539.25, 391.235),
            (1545.64, 25.988), (1551.67, 25.411), (1557.69, 28.087), (1563.72, 31.654), (1569.75, 27.402), (1575.78, 34.408),
            (1581.82, 26.765), (1587.84, 26.351), (1593.87, 33.691), (1599.9, 30.689), (1605.93, 26.743), (1611.96, 27.336),
            (1617.99, 26.883), (1624.02, 26.939), (1630.04, 28.135), (1636.07, 26.273), (1642.1, 25.882), (1648.12, 35.706),
            (1654.16, 29.309), (1660.19, 26.958), (1666.22, 27.208), (1672.24, 27.559), (1678.27, 27.569), (1684.3, 27.185),
            (1690.33, 118.943), (1696.44, 100.552), (1702.55, 27.291), (1708.57, 28.042), (1714.6, 25.691), (1720.63, 23.878),
            (1726.65, 95.499), (1732.75, 29.077), (1738.78, 27.036), (1744.8, 41.78), (1750.84, 28.694), (1756.87, 25.283),
            (1762.9, 233.941), (1769.13, 27.183), (1775.16, 28.058), (1781.19, 27.041), (1787.22, 26.354), (1793.24, 26.549),
            (1799.27, 27.199), (1817.3, 8244.984), (1831.54, 8781.728), (1846.32, 27.739), (1852.35, 27.139), (1858.38, 27.007),
            (1864.41, 26.538), (1870.43, 28.339), (1876.46, 27.167), (1882.49, 27.371), (1888.52, 27.338), (1894.54, 29.973),
            (1900.57, 27.818), (1906.6, 27.363), (1912.63, 28.435), (1918.66, 28.22), (1924.69, 27.883), (1930.71, 28.842),
            (1936.74, 26.992), (1942.77, 138.875), (1948.91, 28.106), (1954.94, 27.938), (1960.96, 55.175), (1967.02, 27.558),
            (1973.05, 28.365), (1979.08, 28.369), (1985.1, 26.693), (1991.13, 28.079), (1997.16, 26.576), (2003.19, 26.143),
            (2009.21, 26.25), (2015.24, 33.469), (2021.27, 27.668), (2027.3, 31.361), (2033.33, 27.372), (2039.36, 27.602),
            (2045.39, 26.232), (2051.41, 27.782), (2057.44, 28.78), (2063.47, 28.234), (2069.5, 27.72), (2075.53, 26.115),
            (2081.55, 27.602), (2087.58, 32.493), (2093.61, 41.876), (2099.66, 28.115), (2105.68, 25.645), (2111.71, 27.488),
            (2117.74, 25.612), (2123.76, 26.635), (2129.79, 25.786), (2135.82, 25.804), (2141.84, 27.604), (2147.87, 28.367),
            (2153.9, 31.309), (2159.93, 27.56), (2165.96, 27.347), (2171.98, 26.603), (2178.01, 27.62), (2184.04, 25.733),
            (2190.06, 27.001), (2196.09, 30.018), (2202.12, 49.695), (2208.17, 27.279), (2214.2, 29.991), (2220.23, 29.979),
            (2226.26, 25.692), (2232.29, 165.43), (2238.45, 26.297), (2244.48, 27.632), (2250.5, 26.757), (2256.53, 28.775),
            (2262.56, 27.861), (2268.59, 28.06), (2274.62, 28.489), (2280.65, 27.921), (2286.67, 27.799), (2292.7, 28.674),
            (2298.73, 29.545), (2304.76, 31.357), (2310.79, 29.251), (2316.82, 26.587), (2322.85, 27.336), (2328.88, 28.511),
            (2334.9, 29.184), (2340.93, 31.432), (2346.96, 34.131), (2353.0, 30.044), (2359.03, 28.353), (2365.06, 32.259),
            (2371.09, 30.081), (2377.12, 419.508), (2383.54, 34.877), (2389.57, 30.087), (2395.6, 27.34), (2401.63, 29.891),
            (2407.66, 26.899), (2413.69, 26.066), (2419.72, 23.815), (2425.74, 24.075), (2431.76, 25.641), (2437.79, 26.128),
            (2443.82, 32.559), (2449.85, 119.024), (2455.97, 26.447), (2461.99, 25.513), (2468.02, 26.735), (2474.05, 25.618),
            (2480.07, 24.61), (2486.1, 30.802), (2492.13, 26.64), (2498.16, 26.67), (2504.18, 27.673), (2510.21, 32.381),
            (2516.24, 26.41), (2522.27, 26.865), (2528.3, 29.198), (2534.33, 25.197), (2540.35, 25.258), (2546.38, 26.006),
            (2552.4, 26.682), (2558.43, 30.058), (2564.46, 25.871), (2570.49, 27.039), (2576.51, 27.449), (2582.54, 27.571),
            (2588.57, 28.936), (2594.6, 31.186), (2600.63, 26.536), (2606.66, 386.094), (2613.04, 26.563), (2619.07, 28.704),
            (2625.1, 29.307), (2631.13, 31.147), (2637.16, 26.466), (2643.19, 25.662), (2649.21, 27.822), (2655.24, 26.887),
            (2661.27, 26.022), (2667.29, 25.944), (2673.32, 26.529), (2679.35, 27.073), (2685.37, 25.293), (2691.4, 29.126),
            (2697.43, 28.542),
        ]
        probes = [{"t_s": t, "latency_ms": lat, "ok": True} for t, lat in probe_pairs]
        res = endurance.check_soak_probe_p99(probes, 2700.0, faults=faults)
        self.assertTrue(res["passed"], res)
        self.assertEqual(res["metric"], "p90")
        self.assertEqual(res["floor_ms"], 100.0)
        self.assertEqual(res["limit_ms"], 100.0)
        self.assertEqual(res["baseline_p90_ms"], 32.592)
        self.assertEqual(res["late_p90_ms"], 34.27)
        self.assertEqual(res["baseline_p99_ms"], 135.246)
        self.assertEqual(res["late_p99_ms"], 302.41)
        self.assertTrue(res["p99_ceiling_ok"])
        self.assertEqual(res["p99_ceiling_ms"], 1000.0)
        self.assertNotIn("reason", res)


    def test_soak_probe_p99_ceiling_and_slow_fraction_test103(self):
        """TEST-103 review: p90 alone hides a slow tail; late p99 must also stay <= 1000 ms."""
        base = [{"t_s": 300.0 + i * 8.0, "latency_ms": 28.0 + (i % 3) * 0.5, "ok": True} for i in range(120)]
        late_lats = [28.0 + (i % 3) * 0.5 for i in range(120)]
        for idx in range(0, 120, 12):  # 10 of 120 would be 8.3%; use 10 probes -> ~8%
            late_lats[idx] = 1500.0
        slow_n = sum(1 for v in late_lats if v == 1500.0)
        self.assertEqual(slow_n, 10)
        late = [{"t_s": 1500.0 + i * 8.0, "latency_ms": v, "ok": True} for i, v in enumerate(late_lats)]
        res = endurance.check_soak_probe_p99(base + late, 2700.0)
        self.assertEqual(res["metric"], "p90")
        self.assertLessEqual(res["late_p90_ms"], res["limit_ms"], res)
        self.assertGreater(res["late_p99_ms"], 1000.0)
        self.assertEqual(res["p99_ceiling_ms"], 1000.0)
        self.assertFalse(res["p99_ceiling_ok"])
        self.assertFalse(res["passed"], res)
        self.assertEqual(res["reason"], "late_p99_above_ceiling")
        self.assertEqual(res["slow_fraction"], round(10 / 120, 4))

        # The ceiling is a parameter; raising it lets the same record pass and drops the reason.
        relaxed = endurance.check_soak_probe_p99(base + late, 2700.0, p99_ceiling_ms=2000.0)
        self.assertTrue(relaxed["passed"], relaxed)
        self.assertTrue(relaxed["p99_ceiling_ok"])
        self.assertNotIn("reason", relaxed)

        # slow_fraction on a small hand-built window: 3 of 30 above limit_ms (100 ms floor).
        sb = [{"t_s": 300.0 + i * 20.0, "latency_ms": 30.0, "ok": True} for i in range(30)]
        sl = [{"t_s": 1500.0 + i * 20.0, "latency_ms": 30.0, "ok": True} for i in range(30)]
        for i in (3, 10, 20):
            sl[i]["latency_ms"] = 400.0
        small = endurance.check_soak_probe_p99(sb + sl, 2700.0)
        self.assertEqual(small["limit_ms"], 100.0)
        self.assertEqual(small["slow_fraction"], 0.1)

        # evaluate_soak_pass_checks threads the ceiling through.
        sig = inspect.signature(endurance.evaluate_soak_pass_checks)
        self.assertEqual(sig.parameters["probe_p99_ceiling_ms"].default, endurance.SOAK_PROBE_P99_CEILING_MS)

    def test_soak_probe_ceiling_keeps_recorded_runs_passing_test103(self):
        """The recorded CI spikes (~386-420 ms) stay far below the 1000 ms ceiling."""
        late_ci = [31.5] * 160
        late_ci[40] = 369.801
        late_ci[90] = 110.443
        base_ci = [32.0] * 160
        probes = (
            [{"t_s": 280.0 + i * 6.5, "latency_ms": v, "ok": True} for i, v in enumerate(base_ci)]
            + [{"t_s": 1500.0 + i * 7.0, "latency_ms": v, "ok": True} for i, v in enumerate(late_ci)]
        )
        res = endurance.check_soak_probe_p99(probes, 2700.0)
        self.assertTrue(res["passed"], res)
        self.assertTrue(res["p99_ceiling_ok"])

    def test_soak_probe_and_output_explicit_wait_secs_test106(self):
        """TEST-106: soak probes and output submits must pass explicit --wait-secs above triple-fault queue drain."""
        import subprocess as _sp

        probe_calls = []

        class _FakeSoakCluster:
            def __init__(self, *_a, **_kw):
                self._master_restarting = threading.Event()
                self._master_task_stats = {}
                self._api_snapshots_taken = 0
                self._api_snapshot_errors = []
                self.forbidden_secrets = ()
                self.compactions = []

            def remote_worker_metadata(self):
                return []

            def start(self):
                pass

            def mark_soak_started(self, _t0):
                pass

            def active_pids(self):
                return {}

            def dir_map(self):
                return {}

            def enter_submit(self, timeout=60.0):
                pass

            def exit_submit(self):
                pass

            def run_client(self, cmd_args, timeout=120.0, master_addr=None):
                cmd = list(cmd_args)
                if cmd[:1] == ["status"]:
                    return _sp.CompletedProcess(cmd, 0, '{"pending_tasks": 0, "running_tasks": 0}\n', "")
                probe_calls.append((cmd, float(timeout)))
                if "--output" in cmd:
                    return _sp.CompletedProcess(
                        cmd,
                        0,
                        json.dumps({"task_id": "22222222-2222-3333-4444-555555555555", "outputs": []}) + "\n",
                        "",
                    )
                return _sp.CompletedProcess(
                    cmd,
                    0,
                    json.dumps({"task_id": "11111111-2222-3333-4444-555555555555", "stdout": "PROBE_OK\n"}) + "\n",
                    "",
                )

            def idle_disk_snapshot(self):
                return {}

            def snapshot_master_task_retries(self):
                pass

            def stop(self):
                pass

            def audit_master_logs(self, expected_task_ids=None):
                return {
                    "master_generations": 1,
                    "result_messages_logged": len(expected_task_ids or ()),
                    "unique_result_tasks": len(expected_task_ids or ()),
                    "multi_result_tasks": {},
                    "queue_record_errors": 0,
                    "missing_from_master_results": [],
                    "untracked_master_results": [],
                    "requeued_task_ids": [],
                    "failover_sweeps": 0,
                    "orphan_requeues": 0,
                    "reaper_failovers": 0,
                    "requeues_logged": 0,
                }

            def leftover_pids(self):
                return []

            def leftover_process_trees(self):
                return []

        with tempfile.TemporaryDirectory() as tmp:
            ns = endurance.build_parser().parse_args(
                ["soak", "--bin", "fake", "--duration", "1s", "--work-dir", tmp, "--no-workspaces"]
            )
            fake_meta = {"size_bytes": 16, "sha256": "0" * 64}
            with (
                mock.patch.object(endurance, "SoakCluster", _FakeSoakCluster),
                mock.patch.object(endurance, "plan_soak_minute", return_value=[]),
                mock.patch.object(endurance, "plan_soak_faults", return_value=[]),
                mock.patch.object(endurance, "generate_seeded_file", return_value=fake_meta),
            ):
                endurance.run_soak(
                    ns,
                    tmp,
                    {
                        "duration_s": 0.05,
                        "sample_interval_s": 0.05,
                        "probe_interval_s": 0.05,
                        "fault_scale": 1.0,
                        "load_scale": 0.1,
                        "workers": 3,
                        "slots": 4,
                        "max_queue_size": 64,
                        "blob_store_mb": 256,
                        "blob_cache_mb": 128,
                        "master_only": False,
                    },
                )

            self.assertGreaterEqual(len(probe_calls), 1, "expected at least one soak probe submit call")
            for cmd, sub_timeout in probe_calls:
                self.assertEqual(cmd[:1], ["submit"])
                self.assertIn("--wait", cmd)
                self.assertIn("--timeout-secs", cmd)
                self.assertIn("--wait-secs", cmd, "soak probe must pass explicit --wait-secs (BUG-36 default is 65s)")
                t_secs = int(cmd[cmd.index("--timeout-secs") + 1])
                w_secs = int(cmd[cmd.index("--wait-secs") + 1])
                self.assertEqual(t_secs, 60)
                self.assertGreaterEqual(w_secs, 180)
                self.assertGreater(sub_timeout, float(w_secs))

            # Part B: output soak task also passes explicit --wait-secs > timeout-secs and subprocess timeout > wait-secs.
            probe_calls.clear()
            out_cluster = _FakeSoakCluster()
            ledger = endurance.TaskLedger()
            endurance._run_output_soak_task(
                out_cluster,
                ledger,
                endurance.sys.executable,
                16,
                42,
                os.path.join(tmp, "out"),
                tmp,
            )
            self.assertEqual(len(probe_calls), 1)
            out_cmd, out_timeout = probe_calls[0]
            self.assertIn("--wait", out_cmd)
            self.assertIn("--timeout-secs", out_cmd)
            self.assertIn("--wait-secs", out_cmd, "soak output task must pass explicit --wait-secs")
            out_t_secs = int(out_cmd[out_cmd.index("--timeout-secs") + 1])
            out_w_secs = int(out_cmd[out_cmd.index("--wait-secs") + 1])
            self.assertEqual(out_t_secs, 600)
            self.assertGreater(out_w_secs, out_t_secs + 5)
            self.assertGreater(out_timeout, float(out_w_secs))


class RemoteSoakCryptoAndValidationTests(unittest.TestCase):
    @staticmethod
    def _mock_sh_for_fake_bin(fake_bin: str):
        orig_sh = endurance.sh
        abs_bin = os.path.abspath(fake_bin)

        def _fake_sh(cmd: List[str], timeout: float = 10.0) -> str:
            if cmd and os.path.abspath(str(cmd[0])) == abs_bin and "--version" in cmd[1:]:
                return "rusty-grid 0.4.4"
            return orig_sh(cmd, timeout=timeout)

        return _fake_sh

    def test_secret_loading_and_control_auth_round_trip_and_rejections(self):
        rs = endurance.remote_soak
        for bad_name in ("", ".", "..", "win a", "../evil", "a/b", "x" * 33):
            with self.assertRaises(ValueError):
                rs.validate_worker_name(bad_name)
        for good_name in ("win-a", "mac_1.box", "w0"):
            self.assertEqual(rs.validate_worker_name(good_name), good_name)

        with tempfile.TemporaryDirectory() as tmp:
            missing = os.path.join(tmp, "missing.secret")
            with self.assertRaises(ValueError):
                rs.load_secret_file(missing)
            short = os.path.join(tmp, "short.secret")
            with open(short, "w", encoding="utf-8") as f:
                f.write("ab" * 8 + "\n")
            with self.assertRaises(ValueError):
                rs.load_secret_file(short)
            for bad_txt in ("# only comment\n\n", "z" * 32 + "\n", "a" * 33 + "\n", "ab" * 257 + "\n"):
                bad_p = os.path.join(tmp, "bad.secret")
                with open(bad_p, "w", encoding="utf-8") as f:
                    f.write(bad_txt)
                with self.assertRaises(ValueError):
                    rs.load_secret_file(bad_p)

            sec_path = os.path.join(tmp, "run.secret")
            secret_text = secrets.token_hex(32)
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write("# cluster run secret comment\n\n  %s  \nsecond-line-ignored\n" % secret_text.upper())
            if os.name != "nt":
                os.chmod(sec_path, 0o600)
            loaded_path, loaded_secret = rs.load_secret_file(sec_path)
            self.assertEqual(loaded_secret, secret_text)
            self.assertEqual(os.path.abspath(sec_path), loaded_path)

            # Permission warning when secret file is readable by group/others
            fake_stat = types.SimpleNamespace(st_mode=0o100644)
            with mock.patch.object(rs.os, "name", "posix"), mock.patch.object(rs.os, "stat", return_value=fake_stat):
                with self.assertWarns(UserWarning):
                    rs.load_secret_file(sec_path)

        key_secret = secrets.token_hex(32)
        wrong_secret = secrets.token_hex(32)
        while wrong_secret == key_secret:
            wrong_secret = secrets.token_hex(32)
        key = rs.derive_control_key(key_secret)
        wrong_key = rs.derive_control_key(wrong_secret)
        expected_settings = {
            "slots": 4,
            "blob_cache_mb": 2048,
            "workspaces": True,
            "rate_mbps": None,
            "delay_ms": 0.0,
        }
        srv = rs.SoakControlServer(
            "127.0.0.1:0",
            key,
            expected_workers=["win-a", "win-b"],
            expected_count=2,
            sample_interval_s=5.0,
            worker_settings=expected_settings,
            # A client sees its reply before the server frees the slot. On a slow runner the default
            # cap of 2 per source then answers 503. The caps have tests of their own.
            max_concurrent_connections=64,
            max_concurrent_per_source=64,
        )
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            url = "http://%s" % srv.connect_addr

            def raw_post(path, body_bytes, headers):
                req = urllib.request.Request(url + path, data=body_bytes, method="POST", headers=headers)
                try:
                    with opener.open(req, timeout=5.0) as resp:
                        return resp.status, dict(resp.headers), resp.read()
                except urllib.error.HTTPError as exc:
                    return exc.code, dict(exc.headers or {}), exc.read() if exc.fp else b""

            reg_a_payload = {"name": "win-a", "instance_id": "inst-a", "settings": dict(expected_settings)}
            body = json.dumps(reg_a_payload).encode("utf-8")
            # Missing auth headers -> 401
            st, _h, _r = raw_post("/v1/register", body, {"Content-Type": "application/json"})
            self.assertEqual(st, 401)

            # Wrong secret key -> 401 and must NOT burn nonce in ReplayGuard
            ts_str = "%.3f" % time.time()
            reusable_nonce = "nonce1234567890"
            bad_sig = rs.sign_request(wrong_key, "POST", "/v1/register", "win-a", ts_str, reusable_nonce, body)
            st, _h, _r = raw_post(
                "/v1/register",
                body,
                {
                    "Content-Type": "application/json",
                    "X-Soak-Worker": "win-a",
                    "X-Soak-Ts": ts_str,
                    "X-Soak-Nonce": reusable_nonce,
                    "X-Soak-Sig": bad_sig,
                },
            )
            self.assertEqual(st, 401)

            # Tampered body under real signature -> 401
            good_sig = rs.sign_request(key, "POST", "/v1/register", "win-a", ts_str, reusable_nonce, body)
            st, _h, _r = raw_post(
                "/v1/register",
                b'{"name":"win-a","instance_id":"inst-a","tampered":true}',
                {
                    "Content-Type": "application/json",
                    "X-Soak-Worker": "win-a",
                    "X-Soak-Ts": ts_str,
                    "X-Soak-Nonce": reusable_nonce,
                    "X-Soak-Sig": good_sig,
                },
            )
            self.assertEqual(st, 401)

            # Short nonce -> 401
            short_sig = rs.sign_request(key, "POST", "/v1/register", "win-a", ts_str, "tiny", body)
            st, _h, _r = raw_post(
                "/v1/register",
                body,
                {
                    "Content-Type": "application/json",
                    "X-Soak-Worker": "win-a",
                    "X-Soak-Ts": ts_str,
                    "X-Soak-Nonce": "tiny",
                    "X-Soak-Sig": short_sig,
                },
            )
            self.assertEqual(st, 401)

            # Expired timestamp -> 401
            old_ts = "%.3f" % (time.time() - 400.0)
            old_nonce = "oldnonce12345678"
            old_sig = rs.sign_request(key, "POST", "/v1/register", "win-a", old_ts, old_nonce, body)
            st, _h, _r = raw_post(
                "/v1/register",
                body,
                {
                    "Content-Type": "application/json",
                    "X-Soak-Worker": "win-a",
                    "X-Soak-Ts": old_ts,
                    "X-Soak-Nonce": old_nonce,
                    "X-Soak-Sig": old_sig,
                },
            )
            self.assertEqual(st, 401)

            # Valid request with reusable_nonce succeeds -> 200, replay of SAME nonce -> 401
            st, _h, resp_raw = raw_post(
                "/v1/register",
                body,
                {
                    "Content-Type": "application/json",
                    "X-Soak-Worker": "win-a",
                    "X-Soak-Ts": ts_str,
                    "X-Soak-Nonce": reusable_nonce,
                    "X-Soak-Sig": good_sig,
                },
            )
            self.assertEqual(st, 200)
            reg_json = json.loads(resp_raw.decode("utf-8"))
            self.assertEqual(reg_json["worker_name"], "win-a")

            st, _h, _r = raw_post(
                "/v1/register",
                body,
                {
                    "Content-Type": "application/json",
                    "X-Soak-Worker": "win-a",
                    "X-Soak-Ts": ts_str,
                    "X-Soak-Nonce": reusable_nonce,
                    "X-Soak-Sig": good_sig,
                },
            )
            self.assertEqual(st, 401)

            # Duplicate live instance with different instance_id -> 403; same instance_id -> 200
            client_a = rs.SignedControlClient(url, "win-a", key)
            st, _ = client_a.post(
                "/v1/register",
                {"name": "win-a", "instance_id": "inst-a-dupe", "settings": dict(expected_settings)},
            )
            self.assertEqual(st, 403)
            st, _ = client_a.post(
                "/v1/register",
                {"name": "win-a", "instance_id": "inst-a", "settings": dict(expected_settings)},
            )
            self.assertEqual(st, 200)

            # Unknown worker in expected_workers allowlist -> 403
            rogue_client = rs.SignedControlClient(url, "rogue", key)
            st, _ = rogue_client.post(
                "/v1/register",
                {"name": "rogue", "instance_id": "inst-r", "settings": dict(expected_settings)},
            )
            self.assertEqual(st, 403)

            # Mismatched worker settings -> 400
            client_b = rs.SignedControlClient(url, "win-b", key)
            bad_settings = dict(expected_settings)
            bad_settings["blob_cache_mb"] = 1024
            st, reg_bad = client_b.post(
                "/v1/register",
                {"name": "win-b", "instance_id": "inst-b", "settings": bad_settings},
            )
            self.assertEqual(st, 400)
            self.assertIn("settings", reg_bad.get("error", ""))

            # Valid win-b register -> 200 and disallowed op in /v1/ack -> 400
            st, reg_b = client_b.post(
                "/v1/register",
                {"name": "win-b", "instance_id": "inst-b", "settings": dict(expected_settings)},
            )
            self.assertEqual(st, 200)
            self.assertEqual(srv.wait_for_agents(2, timeout_s=5.0), ["win-a", "win-b"])
            st, _ = client_b.post(
                "/v1/ack",
                {"run_id": reg_b["run_id"], "cmd_id": "cmd1", "op": "exec_shell", "ok": True},
            )
            self.assertEqual(st, 400)

            # Client rejects tampered response signature (including req_nonce and run_id binding)
            self.assertFalse(
                rs.verify_response(
                    key,
                    200,
                    "/v1/poll",
                    "win-b",
                    "1700000000.0",
                    "respnonce1234",
                    b"{}",
                    "0" * 64,
                    "reqnonce1234",
                    reg_b["run_id"],
                )
            )
            self.assertTrue(
                srv._replay is not None and srv._replay.check_and_record("freshnonce1234", time.time())
            )
            self.assertFalse(srv._replay.check_and_record("freshnonce1234", time.time()))
        finally:
            srv.stop()

    def test_remote_soak_arg_validation_and_sample_merge(self):
        ap = endurance.build_parser()
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "soak.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")

            parsed = endurance.validate_soak_args(
                ap.parse_args(
                    [
                        "soak",
                        "--master-only",
                        "--link",
                        "lan-tcp",
                        "--secret-file",
                        sec_path,
                        "--workers",
                        "2",
                        "--expect-workers",
                        "win-a,win-b",
                        "--duration",
                        "24h",
                    ]
                )
            )
            self.assertTrue(parsed["master_only"])
            self.assertEqual(parsed["link"], "lan-tcp")
            self.assertEqual(parsed["expect_workers"], ["win-a", "win-b"])

            for bad in (
                ["soak", "--master-only", "--link", "lan-tcp"],
                ["soak", "--master-only", "--secret-file", sec_path, "--workers", "2", "--expect-workers", "win-a"],
                ["soak", "--master-only", "--secret-file", sec_path, "--workers", "2", "--expect-workers", "win-a,win-a"],
                ["soak", "--master-only", "--secret-file", sec_path, "--workers", "2", "--link", "lan-quic"],
                ["soak", "--master-only", "--secret-file", sec_path, "--workers", "2", "--link", "quic-relay"],
                ["soak", "--master-only", "--secret-file", sec_path, "--workers", "2", "--link", "bogus"],
            ):
                with self.assertRaises(ValueError, msg="expected ValueError for %s" % bad):
                    endurance.validate_soak_args(ap.parse_args(bad))

            wa_ok = endurance.validate_worker_agent_args(
                ap.parse_args(
                    [
                        "worker-agent",
                        "--master",
                        "127.0.0.1:18500",
                        "--control",
                        "127.0.0.1:18501",
                        "--secret-file",
                        sec_path,
                        "--name",
                        "win-a",
                    ]
                )
            )
            self.assertEqual(wa_ok["name"], "win-a")
            self.assertEqual(wa_ok["orphan_timeout_s"], 900.0)

            wa_ot = endurance.validate_worker_agent_args(
                ap.parse_args(
                    [
                        "worker-agent",
                        "--master",
                        "127.0.0.1:18500",
                        "--control",
                        "127.0.0.1:18501",
                        "--secret-file",
                        sec_path,
                        "--name",
                        "win-a",
                        "--orphan-timeout",
                        "2m",
                    ]
                )
            )
            self.assertEqual(wa_ot["orphan_timeout_s"], 120.0)

            for bad_wa in (
                ["worker-agent", "--master", "127.0.0.1:18500", "--control", "127.0.0.1:18501", "--secret-file", sec_path, "--name", "../bad"],
                ["worker-agent", "--master", "127.0.0.1:18500", "--control", "127.0.0.1:18501", "--secret-file", sec_path, "--name", "win-a", "--poll-interval", "0"],
                ["worker-agent", "--master", "127.0.0.1:18500", "--control", "127.0.0.1:18501", "--secret-file", sec_path, "--name", "win-a", "--orphan-timeout", "0"],
                ["worker-agent", "--master", "127.0.0.1:18500", "--control", "127.0.0.1:18501", "--secret-file", sec_path, "--name", "win-a", "--orphan-timeout=-1m"],
            ):
                with self.assertRaises(ValueError):
                    endurance.validate_worker_agent_args(ap.parse_args(bad_wa))

        master_samples = [
            {"t_s": 0.0, "processes": {"master": {"pid": 1, "rss_bytes": 100, "handles": 10}}, "dirs": {"blob_store_bytes": 10}},
            {"t_s": 60.0, "processes": {"master": {"pid": 1, "rss_bytes": 100, "handles": 10}}, "dirs": {"blob_store_bytes": 20}},
        ]
        remote_samples = {
            "win-a": [
                {"t_s": 1.2, "processes": {"worker_win-a": {"pid": 2, "rss_bytes": 200, "handles": 20}}, "dirs": {"worker_cache_win-a_bytes": 50}},
                {"t_s": 95.0, "processes": {"worker_win-a": {"pid": 2, "rss_bytes": 210, "handles": 21}}, "dirs": {"worker_cache_win-a_bytes": 60}},
            ],
            "win-b": [
                {"t_s": 59.5, "processes": {"worker_win-b": {"pid": 3, "rss_bytes": 300, "handles": 30}}, "dirs": {"worker_cache_win-b_bytes": 70}},
            ],
        }
        merged = endurance.remote_soak.merge_remote_samples(master_samples, remote_samples, sample_interval_s=60.0)
        self.assertEqual([r["t_s"] for r in merged], [0.0, 60.0, 95.0])
        self.assertIn("worker_win-a", merged[0]["processes"])
        self.assertIn("worker_win-b", merged[1]["processes"])
        disk_res = endurance.check_soak_disk_and_journal(
            merged,
            blob_store_limit_bytes=1000,
            worker_cache_limit_bytes=100,
            pinned_headroom_bytes=100,
            idle_sandbox_entries={"win-a": ["cache"], "win-b": ["cache"]},
            tmp_leftovers={"master_blobs_tmp": []},
            compactions=[{"before_bytes": 200, "after_bytes": 24}],
            idle_blob_store_bytes=20,
            idle_worker_cache_bytes={"worker_cache_win-a_bytes": 60, "worker_cache_win-b_bytes": 70},
        )
        self.assertTrue(disk_res["passed"])

    def test_is_worker_entry_connected_accepts_busy_and_rejects_disconnected(self):
        fn = endurance.is_worker_entry_connected
        self.assertTrue(fn({"name": "win-a", "tags": ["id:1", "state:connected"]}))
        self.assertTrue(fn({"name": "win-a", "tags": ["id:1", "state:busy"]}))
        self.assertTrue(fn({"name": "win-a", "tags": ["id:1", "state:idle"]}))
        self.assertTrue(fn({"name": "win-a", "tags": ["id:1"]}))
        self.assertFalse(fn({"name": "win-a", "tags": ["id:1", "state:disconnected"]}))
        self.assertFalse(fn({"name": "win-a", "tags": ["id:1", "state:Disconnected"]}))
        self.assertFalse(fn("not-a-dict"))

    def test_remote_soak_two_mock_worker_agents_loopback(self):
        rs = endurance.remote_soak
        (_echo_host, echo_port), echo_close = _start_echo_server()
        tmp_dir = tempfile.mkdtemp(prefix="ox-mock-remote-soak-")
        agent_threads = []
        srv = None
        try:
            sec_path = os.path.join(tmp_dir, "run.secret")
            secret_text = secrets.token_hex(32)
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secret_text + "\n")
            fake_bin = os.path.join(tmp_dir, "oxideswarm-fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")

            srv = rs.SoakControlServer(
                "127.0.0.1:0",
                rs.derive_control_key(secret_text),
                expected_workers=["win-a", "win-b"],
                expected_count=2,
                sample_interval_s=0.5,
                max_concurrent_per_source=4,
            )

            agents = {}

            def fake_start_worker(agent_self):
                p = subprocess.Popen(
                    [sys.executable, "-c", "import time; time.sleep(60)"],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                agent_self._record_pid_start(p.pid)
                with agent_self._lock:
                    agent_self._worker_proc = p
                    agent_self._worker_log = None
                return int(p.pid)

            with (
                mock.patch.object(rs.WorkerAgent, "_start_worker", fake_start_worker),
                mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
                mock.patch.object(endurance, "check_free_space", return_value={"ok": True}),
                mock.patch.object(endurance, "hardware", return_value={"cpu": "mock-cpu", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
                mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1.0", "machine": "amd64"}),
                mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
            ):
                for name in ("win-a", "win-b"):
                    w_root = os.path.join(tmp_dir, "wroot-" + name)
                    os.makedirs(w_root, exist_ok=True)
                    ag = rs.WorkerAgent(
                        endurance,
                        binary=fake_bin,
                        master_addr="127.0.0.1:%d" % echo_port,
                        control_addr=srv.connect_addr,
                        secret_file=sec_path,
                        name=name,
                        slots=2,
                        sample_interval_s=0.5,
                        work_dir=w_root,
                        poll_interval_s=0.1,
                        connect_timeout_s=120.0,
                    )
                    agents[name] = ag
                    t = threading.Thread(target=ag.run, daemon=True)
                    t.start()
                    agent_threads.append((t, ag))

                self.assertEqual(srv.wait_for_agents(2, timeout_s=120.0), ["win-a", "win-b"])

                # Unauthenticated control attempt is refused while agents are running
                req = urllib.request.Request(
                    "http://%s/v1/poll" % srv.connect_addr,
                    data=b"{}",
                    method="POST",
                    headers={"Content-Type": "application/json"},
                )
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.build_opener(urllib.request.ProxyHandler({})).open(req, timeout=5.0)
                self.assertEqual(ctx.exception.code, 401)
                ctx.exception.close()

                srv.mark_soak_started(time.monotonic())
                time.sleep(0.8)

                ack_kr = srv.dispatch_command("win-a", "kill_restart", {"down_s": 0.2}, timeout_s=60.0)
                res_kr = ack_kr["result"]
                self.assertGreater(res_kr["old_pid"], 0)
                self.assertGreater(res_kr["new_pid"], 0)
                self.assertNotEqual(res_kr["old_pid"], res_kr["new_pid"])
                self.assertTrue(endurance.pid_alive(res_kr["new_pid"]))

                ack_lc = srv.dispatch_command("win-b", "link_cut", {"down_s": 0.2}, timeout_s=60.0)
                self.assertGreaterEqual(ack_lc["result"]["cuts"], 1)

                time.sleep(0.7)
                snap_a = srv.dispatch_command("win-a", "idle_snapshot", {}, timeout_s=60.0)["result"]
                snap_b = srv.dispatch_command("win-b", "idle_snapshot", {}, timeout_s=60.0)["result"]
                merged = rs.merge_remote_samples(
                    [{"t_s": 0.0, "processes": {}, "dirs": {}}, {"t_s": 1.0, "processes": {}, "dirs": {}}],
                    {"win-a": snap_a["samples"], "win-b": snap_b["samples"]},
                    sample_interval_s=0.5,
                )
                all_roles = set()
                for row in merged:
                    all_roles.update(row["processes"].keys())
                self.assertIn("worker_win-a", all_roles)
                self.assertIn("worker_win-b", all_roles)

                sh_a = srv.dispatch_command("win-a", "shutdown", {}, timeout_s=60.0)["result"]
                sh_b = srv.dispatch_command("win-b", "shutdown", {}, timeout_s=60.0)["result"]
                self.assertEqual(sh_a["leftover_pids"], [])
                self.assertEqual(sh_b["leftover_pids"], [])
                self.assertEqual(sh_a["leftover_task_trees"], [])
                self.assertEqual(sh_b["leftover_task_trees"], [])

                for t, _ag in agent_threads:
                    t.join(timeout=120.0)
                    self.assertFalse(t.is_alive())

                endurance.assert_record_private(
                    json.dumps({"samples": merged, "snap_a": snap_a["idle_disk_snapshot"], "snap_b": snap_b["idle_disk_snapshot"]}),
                    forbidden=[secret_text],
                )
        finally:
            for _t, ag in agent_threads:
                ag.request_stop()
            if srv is not None:
                srv.stop()
            echo_close()
            shutil.rmtree(tmp_dir, ignore_errors=True)

    def test_fix1_control_server_stalled_timeout_and_503_cap(self):
        rs = endurance.remote_soak
        key = rs.derive_control_key(secrets.token_hex(32))
        srv = rs.SoakControlServer(
            "127.0.0.1:0",
            key,
            expected_workers=["win-a"],
            expected_count=1,
            sample_interval_s=5.0,
            handler_timeout_s=30.0,
            max_concurrent_connections=2,
            max_concurrent_per_source=4,
        )
        srv_short = rs.SoakControlServer(
            "127.0.0.1:0",
            key,
            expected_workers=["win-a"],
            expected_count=1,
            sample_interval_s=5.0,
            handler_timeout_s=0.45,
            max_concurrent_connections=2,
            max_concurrent_per_source=2,
        )
        socks = []
        try:
            for _ in range(2):
                s = socket.create_connection(("127.0.0.1", srv.port), timeout=5.0)
                s.sendall(b"POST /v1/poll HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                socks.append(s)

            # Hold both concurrency slots on srv (30 s handler timeout) so 3rd sees 503 reliably on slow CI
            cap_wait_end = time.monotonic() + 5.0
            while srv.active_connections < 2 and time.monotonic() < cap_wait_end:
                time.sleep(0.01)
            self.assertEqual(srv.active_connections, 2)

            s3 = socket.create_connection(("127.0.0.1", srv.port), timeout=5.0)
            socks.append(s3)
            s3.sendall(b"POST /v1/poll HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}")
            resp3 = s3.recv(1024)
            self.assertIn(b"503", resp3)

            for s in socks:
                try:
                    s.close()
                except OSError:
                    pass
            socks.clear()

            free_end = time.monotonic() + 5.0
            while srv.active_connections > 0 and time.monotonic() < free_end:
                time.sleep(0.01)
            self.assertEqual(srv.active_connections, 0)

            # Headerless request declaring huge Content-Length is rejected 401 before body arrives
            s4 = socket.create_connection(("127.0.0.1", srv.port), timeout=5.0)
            socks.append(s4)
            s4.sendall(b"POST /v1/poll HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1048576\r\n\r\n")
            resp4 = s4.recv(1024)
            self.assertIn(b"401", resp4)

            # Healthy authenticated client works cleanly afterwards
            client = rs.SignedControlClient("http://%s" % srv.connect_addr, "win-a", key)
            st, reg = client.post("/v1/register", {"name": "win-a", "instance_id": "inst-1"})
            self.assertEqual(st, 200)
            self.assertTrue(reg["run_id"])

            # Separate short-timeout server closes a stalled pre-auth connection on timeout (EOF)
            stalled = socket.create_connection(("127.0.0.1", srv_short.port), timeout=5.0)
            socks.append(stalled)
            stalled.sendall(b"POST /v1/poll HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            stalled.settimeout(5.0)
            self.assertEqual(stalled.recv(1024), b"")

            short_free_end = time.monotonic() + 3.0
            while srv_short.active_connections > 0 and time.monotonic() < short_free_end:
                time.sleep(0.02)
            self.assertEqual(srv_short.active_connections, 0)
        finally:
            for s in socks:
                try:
                    s.close()
                except OSError:
                    pass
            srv_short.stop()
            srv.stop()

    @staticmethod
    def _drain_http_post_request(conn: socket.socket) -> None:
        buf = b""
        while b"\r\n\r\n" not in buf:
            chunk = conn.recv(4096)
            if not chunk:
                return
            buf += chunk
        head, _, tail = buf.partition(b"\r\n\r\n")
        content_length = 0
        for line in head.split(b"\r\n")[1:]:
            name, sep, value = line.partition(b":")
            if sep and name.strip().lower() == b"content-length":
                content_length = int(value.strip())
                break
        remaining = max(0, content_length - len(tail))
        while remaining > 0:
            chunk = conn.recv(min(4096, remaining))
            if not chunk:
                break
            remaining -= len(chunk)

    def test_fix2_client_rejects_oversized_reply_before_reading(self):
        rs = endurance.remote_soak
        key = rs.derive_control_key(secrets.token_hex(32))

        def serve_one(raw_response_head: bytes, body_chunks: Iterable[bytes]):
            lsock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            lsock.bind(("127.0.0.1", 0))
            lsock.listen(2)
            lsock.settimeout(5.0)
            port = lsock.getsockname()[1]

            def _run():
                try:
                    conn, _addr = lsock.accept()
                    with conn:
                        conn.settimeout(5.0)
                        RemoteSoakCryptoAndValidationTests._drain_http_post_request(conn)
                        conn.sendall(raw_response_head)
                        for ch in body_chunks:
                            conn.sendall(ch)
                        try:
                            conn.shutdown(socket.SHUT_WR)
                            conn.settimeout(1.0)
                            conn.recv(64)
                        except OSError:
                            pass
                except OSError:
                    pass
                finally:
                    try:
                        lsock.close()
                    except OSError:
                        pass

            th = threading.Thread(target=_run, daemon=True)
            th.start()
            return port, th

        # Case A: Content-Length > cap rejected before reading body
        p_cl, th_cl = serve_one(
            b"HTTP/1.1 200 OK\r\nContent-Length: 67108864\r\nConnection: close\r\n\r\n",
            [],
        )
        c1 = rs.SignedControlClient("http://127.0.0.1:%d" % p_cl, "win-a", key, max_reply_bytes=1024)
        with self.assertRaises(rs.ControlProtocolError) as ctx_cl:
            c1.post("/v1/poll", {"run_id": "r1"}, timeout_s=5.0)
        self.assertIn("Content-Length", str(ctx_cl.exception))
        th_cl.join(timeout=5.0)

        # Case B: Unbounded stream (no Content-Length) stopped at cap + 1 before HMAC verify
        p_st, th_st = serve_one(
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n",
            [b"x" * 4096],
        )
        c2 = rs.SignedControlClient("http://127.0.0.1:%d" % p_st, "win-a", key, max_reply_bytes=1024)
        with self.assertRaises(rs.ControlProtocolError) as ctx_st:
            c2.post("/v1/poll", {"run_id": "r1"}, timeout_s=5.0)
        self.assertIn("cap", str(ctx_st.exception))
        th_st.join(timeout=5.0)

    def test_fix3_response_binds_req_nonce_and_run_id_and_agent_dedupes_cmd_id(self):
        rs = endurance.remote_soak
        key = rs.derive_control_key(secrets.token_hex(32))

        # Request nonce and run_id are MAC-bound into response signatures
        ts_str = "%.3f" % time.time()
        body = b'{"run_id":"run-A","command":{"cmd_id":"c1","op":"link_cut","payload":{"down_s":0.1}}}\n'
        sig = rs.sign_response(key, 200, "/v1/poll", "win-a", ts_str, "srvnonce1111", body, "reqnonce1111", "run-A")
        self.assertTrue(
            rs.verify_response(key, 200, "/v1/poll", "win-a", ts_str, "srvnonce1111", body, sig, "reqnonce1111", "run-A")
        )
        self.assertFalse(
            rs.verify_response(key, 200, "/v1/poll", "win-a", ts_str, "srvnonce1111", body, sig, "reqnonce2222", "run-A")
        )
        self.assertFalse(
            rs.verify_response(key, 200, "/v1/poll", "win-a", ts_str, "srvnonce1111", body, sig, "reqnonce1111", "run-B")
        )

        # Replay of genuine signed server reply under a second request's req_nonce must be rejected
        lsock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        lsock.bind(("127.0.0.1", 0))
        lsock.listen(2)
        lsock.settimeout(5.0)
        port = lsock.getsockname()[1]

        def _replay_srv():
            try:
                conn, _addr = lsock.accept()
                with conn:
                    conn.settimeout(5.0)
                    RemoteSoakCryptoAndValidationTests._drain_http_post_request(conn)
                    reply = (
                        "HTTP/1.1 200 OK\r\n"
                        "Content-Type: application/json\r\n"
                        "Content-Length: %d\r\n"
                        "X-Soak-Ts: %s\r\n"
                        "X-Soak-Nonce: srvnonce1111\r\n"
                        "X-Soak-Req-Nonce: reqnonce1111\r\n"
                        "X-Soak-Run-Id: run-A\r\n"
                        "X-Soak-Sig: %s\r\n"
                        "Connection: close\r\n\r\n"
                        % (len(body), ts_str, sig)
                    ).encode("utf-8") + body
                    conn.sendall(reply)
                    try:
                        conn.shutdown(socket.SHUT_WR)
                        conn.settimeout(1.0)
                        conn.recv(64)
                    except OSError:
                        pass
            finally:
                lsock.close()

        th = threading.Thread(target=_replay_srv, daemon=True)
        th.start()
        client = rs.SignedControlClient("http://127.0.0.1:%d" % port, "win-a", key)
        with self.assertRaises(rs.ControlProtocolError):
            client.post("/v1/poll", {"run_id": "run-A"}, timeout_s=5.0)
        th.join(timeout=5.0)

        # WorkerAgent executes a repeated cmd_id only once and re-acks cached result
        (_echo_host, echo_port), echo_close = _start_echo_server()
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")
            w_root = os.path.join(tmp, "wroot")
            os.makedirs(w_root, exist_ok=True)

            exec_calls: List[str] = []
            ack_calls: List[Dict[str, Any]] = []
            poll_seq = iter(
                [
                    (200, {"run_id": "run-dedup", "soak_running": True, "elapsed_s": 0.0, "command": {"cmd_id": "dup-1", "op": "link_cut", "payload": {"down_s": 0.01}}}),
                    (200, {"run_id": "run-dedup", "soak_running": True, "elapsed_s": 0.1, "command": {"cmd_id": "dup-1", "op": "link_cut", "payload": {"down_s": 0.01}}}),
                    (200, {"run_id": "run-dedup", "soak_running": True, "elapsed_s": 0.2, "command": {"cmd_id": "stop-1", "op": "shutdown", "payload": {}}}),
                ]
            )

            with (
                mock.patch.object(rs.WorkerAgent, "_start_worker", lambda s: 0),
                mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
                mock.patch.object(endurance, "check_free_space", return_value={"ok": True}),
                mock.patch.object(endurance, "hardware", return_value={"cpu": "mock", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
                mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1", "machine": "amd64"}),
                mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
            ):
                ag = rs.WorkerAgent(
                    endurance,
                    binary=fake_bin,
                    master_addr="127.0.0.1:%d" % echo_port,
                    control_addr="127.0.0.1:18501",
                    secret_file=sec_path,
                    name="win-a",
                    work_dir=w_root,
                    poll_interval_s=0.1,
                )
                orig_exec = ag._execute_command

                def spy_exec(cmd):
                    exec_calls.append(str(cmd.get("cmd_id")))
                    return orig_exec(cmd)

                def fake_post(path, payload, timeout_s=15.0):
                    if path == "/v1/register":
                        return 200, {"run_id": "run-dedup", "sample_interval_s": 60.0, "soak_running": True, "elapsed_s": 0.0}
                    if path == "/v1/poll":
                        return next(poll_seq)
                    if path == "/v1/ack":
                        ack_calls.append(dict(payload))
                        return 200, {"ok": True, "cmd_id": payload["cmd_id"]}
                    raise AssertionError("unexpected path %s" % path)

                ag._execute_command = spy_exec  # type: ignore[method-assign]
                ag._client.post = fake_post  # type: ignore[method-assign]
                rc = ag.run()
            echo_close()
            self.assertEqual(rc, 0)
            self.assertEqual(exec_calls, ["dup-1", "stop-1"])
            self.assertEqual([a["cmd_id"] for a in ack_calls], ["dup-1", "dup-1", "stop-1"])
            self.assertTrue(all(a["ok"] for a in ack_calls))

    def test_fix4_agent_orphan_timeout_skipped_verify_and_session_end(self):
        rs = endurance.remote_soak
        (_echo_host, echo_port), echo_close = _start_echo_server()
        tmp = tempfile.mkdtemp(prefix="ox-fix4-")
        srv = None
        try:
            sec_text = secrets.token_hex(32)
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(sec_text + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")

            srv = rs.SoakControlServer(
                "127.0.0.1:0",
                rs.derive_control_key(sec_text),
                expected_workers=["win-a"],
                expected_count=1,
                sample_interval_s=60.0,
                max_concurrent_per_source=8,
            )

            started_pids: List[int] = []

            def fake_start_worker(agent_self):
                p = subprocess.Popen(
                    [sys.executable, "-c", "import time; time.sleep(60)"],
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                agent_self._record_pid_start(p.pid)
                started_pids.append(int(p.pid))
                with agent_self._lock:
                    agent_self._worker_proc = p
                    agent_self._worker_log = None
                return int(p.pid)

            with (
                mock.patch.object(rs.WorkerAgent, "_start_worker", fake_start_worker),
                mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
                mock.patch.object(endurance, "check_free_space", return_value={"ok": True}),
                mock.patch.object(endurance, "hardware", return_value={"cpu": "mock", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
                mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1", "machine": "amd64"}),
                mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
            ):
                # Subtest A: orphan timeout stops child worker and returns 1
                ag_orphan = rs.WorkerAgent(
                    endurance,
                    binary=fake_bin,
                    master_addr="127.0.0.1:%d" % echo_port,
                    control_addr=srv.connect_addr,
                    secret_file=sec_path,
                    name="win-a",
                    work_dir=os.path.join(tmp, "w-orphan"),
                    poll_interval_s=0.1,
                    connect_timeout_s=30.0,
                    orphan_timeout_s=0.45,
                )
                rc_box: List[int] = []
                t = threading.Thread(target=lambda: rc_box.append(ag_orphan.run()), daemon=True)
                t.start()
                self.assertEqual(srv.wait_for_agents(1, timeout_s=30.0), ["win-a"])
                srv.stop()
                srv = None
                t.join(timeout=15.0)
                self.assertFalse(t.is_alive())
                self.assertEqual(rc_box, [1])
                self.assertEqual(len(started_pids), 1)
                self.assertFalse(endurance.pid_alive(started_pids[0]))

                # Subtest B: ControlProtocolError skips poll instead of crashing; 400 run_id mismatch exits 0
                ag_skip = rs.WorkerAgent(
                    endurance,
                    binary=fake_bin,
                    master_addr="127.0.0.1:%d" % echo_port,
                    control_addr="127.0.0.1:18501",
                    secret_file=sec_path,
                    name="win-a",
                    work_dir=os.path.join(tmp, "w-skip"),
                    poll_interval_s=0.1,
                    orphan_timeout_s=30.0,
                )
                poll_actions = iter(
                    [
                        rs.ControlProtocolError("bad reply mac"),
                        (200, {"run_id": "r1", "soak_running": True, "elapsed_s": 0.1, "command": None}),
                        (400, {"error": "run_id mismatch"}),
                    ]
                )

                def stub_post(path, payload, timeout_s=15.0):
                    if path == "/v1/register":
                        return 200, {"run_id": "r1", "sample_interval_s": 60.0, "soak_running": True, "elapsed_s": 0.0}
                    if path == "/v1/poll":
                        act = next(poll_actions)
                        if isinstance(act, Exception):
                            raise act
                        return act
                    raise AssertionError("unexpected path %s" % path)

                ag_skip._client.post = stub_post  # type: ignore[method-assign]
                rc_skip = ag_skip.run()
                self.assertEqual(rc_skip, 0)
                self.assertEqual(ag_skip._skipped_polls_verify, 1)
                self.assertEqual(len(started_pids), 2)
                self.assertFalse(endurance.pid_alive(started_pids[1]))
        finally:
            if srv is not None:
                srv.stop()
            echo_close()
            shutil.rmtree(tmp, ignore_errors=True)

    def test_fix5_missing_remote_evidence_fails_checks_and_writes_record(self):
        rs = endurance.remote_soak
        # Direct unit checks on evaluate_soak_pass_checks
        times = [0.0] + [300.0 + i * 70.0 for i in range(12)] + [1900.0 + i * 70.0 for i in range(12)]
        samples_only_a = [
            {
                "t_s": t,
                "processes": {
                    "master": {"pid": 1001, "rss_bytes": 40 * endurance.MIB, "handles": 100},
                    "worker_win-a": {"pid": 2001, "rss_bytes": 30 * endurance.MIB, "handles": 80},
                },
                "dirs": {"blob_store_bytes": 10 * endurance.MIB, "worker_cache_win-a_bytes": 10 * endurance.MIB},
            }
            for t in times
        ]
        # worker_win-b present only in baseline window, missing from late window
        samples_b_early_only = copy.deepcopy(samples_only_a)
        samples_b_early_only[1]["processes"]["worker_win-b"] = {"pid": 3001, "rss_bytes": 30 * endurance.MIB, "handles": 80}

        lg = endurance.TaskLedger()
        tid = "t-ok-1"
        lg.record_submit(tid, expected_outcome="ok")
        lg.record_result(tid, outcome="ok")
        master_audit = {
            "unique_result_tasks": 1,
            "multi_result_tasks": {},
            "queue_record_errors": 0,
            "missing_from_master_results": [],
            "untracked_master_results": [],
        }
        probes = (
            [{"t_s": 300.0 + i * 28.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
            + [{"t_s": 1520.0 + i * 32.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
        )
        common_kw = dict(
            ledger_audit=lg.audit(),
            probes=probes,
            duration_s=2700.0,
            blob_store_limit_bytes=256 * endurance.MIB,
            worker_cache_limit_bytes=128 * endurance.MIB,
            pinned_headroom_bytes=64 * endurance.MIB,
            worker_pinned_headroom_bytes=64 * endurance.MIB,
            idle_sandbox_entries={"win-a": ["cache", ".locks"], "win-b": ["cache", ".locks"]},
            tmp_leftovers={"master_blobs_tmp": []},
            compactions=[{"before_bytes": 50000, "after_bytes": 24}],
            idle_blob_store_bytes=10 * endurance.MIB,
            idle_worker_cache_bytes={"worker_cache_win-a_bytes": 10 * endurance.MIB, "worker_cache_win-b_bytes": 10 * endurance.MIB},
            master_audit=master_audit,
        )

        # Missing worker_win-b samples entirely -> fail 2_resource_plateau
        res_missing_b = endurance.evaluate_soak_pass_checks(
            samples=samples_only_a,
            leftover_pids=[],
            expected_process_roles=["master", "worker_win-a", "worker_win-b"],
            missing_remote_shutdowns=[],
            **common_kw,
        )
        self.assertFalse(res_missing_b["checks"]["2_resource_plateau"]["passed"])
        self.assertEqual(res_missing_b["checks"]["2_resource_plateau"]["missing_roles"], ["worker_win-b"])

        # worker_win-b only in baseline window -> fail 2_resource_plateau
        res_early_b = endurance.evaluate_soak_pass_checks(
            samples=samples_b_early_only,
            leftover_pids=[],
            expected_process_roles=["master", "worker_win-a", "worker_win-b"],
            missing_remote_shutdowns=[],
            **common_kw,
        )
        self.assertFalse(res_early_b["checks"]["2_resource_plateau"]["passed"])
        self.assertEqual(res_early_b["checks"]["2_resource_plateau"]["missing_roles"], ["worker_win-b"])

        # Missing remote shutdown + duplicate raw PID on two different workers
        res_shutdown = endurance.evaluate_soak_pass_checks(
            samples=samples_only_a,
            leftover_pids=[{"worker": "win-a", "pid": 42}, {"worker": "win-b", "pid": 42}],
            expected_process_roles=["master", "worker_win-a"],
            missing_remote_shutdowns=["win-b"],
            **common_kw,
        )
        self.assertFalse(res_shutdown["checks"]["5_clean_stop"]["passed"])
        self.assertEqual(res_shutdown["checks"]["5_clean_stop"]["missing_remote_shutdowns"], ["win-b"])
        self.assertEqual(
            res_shutdown["checks"]["5_clean_stop"]["leftover_pids"],
            [{"worker": "win-a", "pid": 42}, {"worker": "win-b", "pid": 42}],
        )

        # End-to-end cmd_soak with mocked RemoteSoakCluster where win-b fails idle_snapshot & shutdown
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")
            out_json = os.path.join(tmp, "soak_record.json")

            def _fake_subprocess_run(cmd, **_kw):
                if isinstance(cmd, list) and "secret" in cmd and "show" in cmd:
                    return subprocess.CompletedProcess(cmd, 0, "dash-tok-secret\n", "")
                return subprocess.CompletedProcess(cmd, 0, "ok\n", "")

            with (
                mock.patch.object(rs.subprocess, "run", side_effect=_fake_subprocess_run),
                mock.patch.object(endurance, "check_free_space", return_value={"ok": True, "free_bytes": 100 * endurance.GIB, "required_bytes": 1 * endurance.GIB}),
                mock.patch.object(endurance, "hardware", return_value={"cpu": "mock", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
                mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1", "machine": "amd64"}),
                mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
                mock.patch.object(endurance, "build_profile", return_value="release"),
                mock.patch.object(endurance, "measure_tcp_rtt_ms", return_value=0.1),
                mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
            ):
                cl = rs.create_remote_soak_cluster(
                    endurance,
                    binary=fake_bin,
                    workdir=os.path.join(tmp, "cl"),
                    workers=2,
                    slots=2,
                    blob_store_mb=256,
                    blob_cache_mb=128,
                    max_queue_size=8,
                    workspaces=False,
                    session_resume_hold_secs=None,
                    master_listen="127.0.0.1:0",
                    control_listen="127.0.0.1:0",
                    secret_file=sec_path,
                    expect_workers=["win-a", "win-b"],
                    register_timeout_s=10.0,
                    sample_interval_s=0.5,
                )

                class _FakeSrv:
                    def dispatch_command(self, wname, op, _payload=None, timeout_s=120.0):
                        if wname == "win-b" and op in ("idle_snapshot", "shutdown"):
                            raise RuntimeError("timed out talking to %s" % wname)
                        if op == "idle_snapshot":
                            return {
                                "ok": True,
                                "result": {
                                    "samples": [
                                        {"t_s": 0.1, "processes": {"worker_win-a": {"pid": 11, "rss_bytes": 100, "handles": 10, "threads": 4, "cpu_seconds": 0.1}}, "dirs": {"worker_cache_win-a_bytes": 10}},
                                        {"t_s": 0.6, "processes": {"worker_win-a": {"pid": 11, "rss_bytes": 100, "handles": 10, "threads": 4, "cpu_seconds": 0.1}}, "dirs": {"worker_cache_win-a_bytes": 10}},
                                    ],
                                    "idle_disk_snapshot": {"sandbox_entries": ["cache", ".locks"], "worker_cache_bytes": 10, "cache_tmp": [], "locks": []},
                                },
                            }
                        if op == "shutdown":
                            return {"ok": True, "result": {"leftover_pids": [77], "leftover_task_trees": []}}
                        return {"ok": True, "result": {}}

                    def worker_metadata(self):
                        return [{"name": "win-a"}, {"name": "win-b"}]

                    def mark_soak_started(self, _t0):
                        return

                    def stop(self):
                        return

                cl.control_server = _FakeSrv()
                cl.worker_names = ["win-a", "win-b"]
                cl.start = lambda: cl  # type: ignore[method-assign]
                cl.stop_master = lambda reason="final_stop": {"reason": reason, "before_bytes": 100, "after_bytes": 24, "shrank": True}  # type: ignore[method-assign]
                cl.active_pids = lambda: {"master": 999}  # type: ignore[method-assign]
                cl.audit_master_logs = lambda expected_task_ids=(): {  # type: ignore[method-assign]
                    "unique_result_tasks": len(list(expected_task_ids)),
                    "multi_result_tasks": {},
                    "queue_record_errors": 0,
                    "missing_from_master_results": [],
                    "untracked_master_results": [],
                    "failover_sweeps": 0,
                    "requeues_logged": 0,
                    "requeued_task_ids": [],
                }
                cl.leftover_process_trees = lambda: []  # type: ignore[method-assign]

                def _fake_run_client(args_list, **_kw):
                    if args_list and args_list[0] == "status":
                        return subprocess.CompletedProcess(args_list, 0, '{"pending_tasks":0,"running_tasks":0}\n', "")
                    return subprocess.CompletedProcess(args_list, 0, '{"status":"completed","exit_code":0,"task_id":"t-mock"}\n', "")

                cl.run_client = _fake_run_client  # type: ignore[method-assign]

                ap = endurance.build_parser()
                ns = ap.parse_args(
                    [
                        "soak",
                        "--bin",
                        fake_bin,
                        "--master-only",
                        "--secret-file",
                        sec_path,
                        "--expect-workers",
                        "win-a,win-b",
                        "--workers",
                        "2",
                        "--duration",
                        "1s",
                        "--sample-interval",
                        "0.5s",
                        "--fault-scale",
                        "0.01",
                        "--load-scale",
                        "0.1",
                        "--work-dir",
                        os.path.join(tmp, "work"),
                        "--out",
                        out_json,
                    ]
                )
                with mock.patch.object(rs, "create_remote_soak_cluster", return_value=cl):
                    rc_soak = endurance.cmd_soak(ns)
                self.assertEqual(rc_soak, 1)
                self.assertTrue(os.path.isfile(out_json))
                with open(out_json, encoding="utf-8") as rf:
                    rec = json.load(rf)
                self.assertFalse(rec["all_passed"])
                c_map = rec["soak"]["pass_checks"]
                self.assertFalse(c_map["2_resource_plateau"]["passed"])
                self.assertIn("worker_win-b", c_map["2_resource_plateau"].get("missing_roles", []))
                self.assertFalse(c_map["3_disk_and_journal"]["passed"])
                self.assertFalse(c_map["5_clean_stop"]["passed"])
                self.assertEqual(c_map["5_clean_stop"]["missing_remote_shutdowns"], ["win-b"])
                self.assertEqual(c_map["5_clean_stop"]["leftover_pids"], [{"worker": "win-a", "pid": 77}])
                errs = rec["soak"].get("remote_evidence_errors") or []
                self.assertEqual([(e["worker"], e["phase"]) for e in errs], [("win-b", "idle_snapshot"), ("win-b", "shutdown")])

    def test_fix8_resolve_dashboard_token_private_env_and_raises(self):
        rs = endurance.remote_soak
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")
            workdir = os.path.join(tmp, "cluster")
            seen_envs: List[Dict[str, str]] = []

            def fake_ok_run(cmd, **kw):
                if isinstance(cmd, list) and "secret" in cmd and "show" in cmd:
                    seen_envs.append(dict(kw.get("env") or {}))
                    return subprocess.CompletedProcess(cmd, 0, "tok-from-private-env\n", "")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            def fake_fail_run(cmd, **_kw):
                if isinstance(cmd, list) and "secret" in cmd and "show" in cmd:
                    return subprocess.CompletedProcess(cmd, 1, "", "boom")
                return subprocess.CompletedProcess(cmd, 0, "", "")

            with mock.patch.dict(os.environ, {"OXIDESWARM_SECRET": "must-be-stripped", "RUSTY_GRID_CONFIG": "/real/cfg.toml"}):
                with mock.patch.object(rs.subprocess, "run", side_effect=fake_ok_run):
                    cl = rs.create_remote_soak_cluster(
                        endurance,
                        binary=fake_bin,
                        workdir=workdir,
                        workers=2,
                        slots=4,
                        blob_store_mb=256,
                        blob_cache_mb=128,
                        max_queue_size=8,
                        workspaces=True,
                        session_resume_hold_secs=None,
                        master_listen="127.0.0.1:0",
                        control_listen="127.0.0.1:0",
                        secret_file=sec_path,
                        expect_workers=["win-a", "win-b"],
                        register_timeout_s=10.0,
                        sample_interval_s=60.0,
                    )
            self.assertEqual(cl.dashboard_token, "tok-from-private-env")
            self.assertEqual(len(seen_envs), 1)
            env_used = seen_envs[0]
            self.assertTrue(env_used["HOME"].startswith(os.path.abspath(workdir)))
            self.assertTrue(env_used["USERPROFILE"].startswith(os.path.abspath(workdir)))
            self.assertTrue(env_used["OXIDESWARM_HOME"].startswith(os.path.abspath(workdir)))
            self.assertTrue(env_used["RUSTY_GRID_CONFIG"].endswith("empty.toml"))
            self.assertNotIn("OXIDESWARM_SECRET", env_used)
            self.assertEqual(env_used["OXIDESWARM_SECRET_FILE"], os.path.abspath(sec_path))

            # Must raise RuntimeError on non-zero returncode or empty stdout
            with mock.patch.object(rs.subprocess, "run", side_effect=fake_fail_run):
                with self.assertRaises(RuntimeError):
                    rs.create_remote_soak_cluster(
                        endurance,
                        binary=fake_bin,
                        workdir=workdir,
                        workers=2,
                        slots=4,
                        blob_store_mb=256,
                        blob_cache_mb=128,
                        max_queue_size=8,
                        workspaces=True,
                        session_resume_hold_secs=None,
                        master_listen="127.0.0.1:0",
                        control_listen="127.0.0.1:0",
                        secret_file=sec_path,
                        expect_workers=["win-a", "win-b"],
                        register_timeout_s=10.0,
                        sample_interval_s=60.0,
                    )

    @staticmethod
    def _make_passing_soak_check_inputs():
        times = [0.0] + [300.0 + i * 70.0 for i in range(12)] + [1900.0 + i * 70.0 for i in range(12)]
        samples = [
            {
                "t_s": t,
                "processes": {
                    "master": {"pid": 1001, "rss_bytes": 40 * endurance.MIB, "handles": 100},
                    "worker_win-a": {"pid": 2001, "rss_bytes": 30 * endurance.MIB, "handles": 80},
                },
                "dirs": {"blob_store_bytes": 10 * endurance.MIB, "worker_cache_win-a_bytes": 10 * endurance.MIB},
            }
            for t in times
        ]
        lg = endurance.TaskLedger()
        lg.record_submit("t-ok-1", expected_outcome="ok")
        lg.record_result("t-ok-1", outcome="ok")
        master_audit = {
            "unique_result_tasks": 1,
            "multi_result_tasks": {},
            "queue_record_errors": 0,
            "missing_from_master_results": [],
            "untracked_master_results": [],
        }
        probes = (
            [{"t_s": 300.0 + i * 28.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
            + [{"t_s": 1520.0 + i * 32.0, "latency_ms": 20.0, "ok": True} for i in range(36)]
        )
        return dict(
            ledger_audit=lg.audit(),
            samples=samples,
            probes=probes,
            duration_s=2700.0,
            blob_store_limit_bytes=256 * endurance.MIB,
            worker_cache_limit_bytes=128 * endurance.MIB,
            pinned_headroom_bytes=64 * endurance.MIB,
            worker_pinned_headroom_bytes=64 * endurance.MIB,
            idle_sandbox_entries={"win-a": ["cache", ".locks"]},
            tmp_leftovers={"master_blobs_tmp": []},
            compactions=[{"before_bytes": 50000, "after_bytes": 24}],
            leftover_pids=[],
            idle_blob_store_bytes=10 * endurance.MIB,
            idle_worker_cache_bytes={"worker_cache_win-a_bytes": 10 * endurance.MIB},
            master_audit=master_audit,
            expected_process_roles=["master", "worker_win-a"],
            missing_remote_shutdowns=[],
        )

    @staticmethod
    def _make_mock_remote_cluster(tmp_dir: str, fake_bin: str, sec_path: str, expect_workers):
        rs = endurance.remote_soak
        with mock.patch.object(
            rs.subprocess,
            "run",
            return_value=subprocess.CompletedProcess(["oxideswarm"], 0, "dash-tok-secret\n", ""),
        ):
            cl = rs.create_remote_soak_cluster(
                endurance,
                binary=fake_bin,
                workdir=os.path.join(tmp_dir, "cl"),
                workers=len(expect_workers),
                slots=2,
                blob_store_mb=256,
                blob_cache_mb=128,
                max_queue_size=8,
                workspaces=False,
                session_resume_hold_secs=None,
                master_listen="127.0.0.1:0",
                control_listen="127.0.0.1:0",
                secret_file=sec_path,
                expect_workers=list(expect_workers),
                register_timeout_s=10.0,
                sample_interval_s=0.5,
            )
        cl.start = lambda: cl  # type: ignore[method-assign]
        cl.stop_master = lambda reason="final_stop": {"reason": reason, "before_bytes": 100, "after_bytes": 24, "shrank": True}  # type: ignore[method-assign]
        cl.active_pids = lambda: {"master": 999}  # type: ignore[method-assign]
        cl.audit_master_logs = lambda expected_task_ids=(): {  # type: ignore[method-assign]
            "unique_result_tasks": len(list(expected_task_ids)),
            "multi_result_tasks": {},
            "queue_record_errors": 0,
            "missing_from_master_results": [],
            "untracked_master_results": [],
            "failover_sweeps": 0,
            "requeues_logged": 0,
            "requeued_task_ids": [],
        }
        cl.leftover_process_trees = lambda: []  # type: ignore[method-assign]

        def _fake_run_client(args_list, **_kw):
            if args_list and args_list[0] == "status":
                return subprocess.CompletedProcess(args_list, 0, '{"pending_tasks":0,"running_tasks":0}\n', "")
            return subprocess.CompletedProcess(args_list, 0, '{"status":"completed","exit_code":0,"task_id":"t-mock"}\n', "")

        cl.run_client = _fake_run_client  # type: ignore[method-assign]
        return cl

    def _run_common_soak_mocks(self, fake_bin: str):
        return (
            mock.patch.object(endurance, "check_free_space", return_value={"ok": True, "free_bytes": 100 * endurance.GIB, "required_bytes": 1 * endurance.GIB}),
            mock.patch.object(endurance, "hardware", return_value={"cpu": "mock", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
            mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1", "machine": "amd64"}),
            mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
            mock.patch.object(endurance, "build_profile", return_value="release"),
            mock.patch.object(endurance, "measure_tcp_rtt_ms", return_value=0.1),
            mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
        )

    def test_fix4_skipped_poll_counters_recorded_and_fail_all_passed(self):
        rs = endurance.remote_soak
        # Part 1: evaluate_soak_pass_checks accepts transport skips but fails all_passed on verify skips
        base_kw = self._make_passing_soak_check_inputs()
        ok_res = endurance.evaluate_soak_pass_checks(
            remote_workers=[{"name": "win-a", "skipped_polls_verify": 0, "skipped_polls_transport": 4}],
            **base_kw,
        )
        self.assertTrue(ok_res["all_passed"])
        self.assertNotIn("remote_verify_failures", ok_res)

        bad_res = endurance.evaluate_soak_pass_checks(
            remote_workers=[{"name": "win-a", "skipped_polls_verify": 1, "skipped_polls_transport": 0}],
            **base_kw,
        )
        self.assertFalse(bad_res["all_passed"])
        self.assertEqual(bad_res.get("remote_verify_failures"), {"win-a": 1})

        nameless_bad = endurance.evaluate_soak_pass_checks(
            remote_workers=[{"skipped_polls_verify": 2}],
            **base_kw,
        )
        self.assertFalse(nameless_bad["all_passed"])

        # Part 2: real SoakControlServer + WorkerAgent preserve skip counters through idle_snapshot and shutdown
        (_echo_host, echo_port), echo_close = _start_echo_server()
        tmp = tempfile.mkdtemp(prefix="ox-fix4-cnt-")
        srv = None
        try:
            sec_text = secrets.token_hex(32)
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(sec_text + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")
            srv = rs.SoakControlServer(
                "127.0.0.1:0",
                rs.derive_control_key(sec_text),
                expected_workers=["win-a"],
                expected_count=1,
                sample_interval_s=60.0,
                max_concurrent_per_source=8,
            )
            with (
                mock.patch.object(rs.WorkerAgent, "_start_worker", lambda s: 0),
                mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
                mock.patch.object(endurance, "check_free_space", return_value={"ok": True}),
                mock.patch.object(endurance, "hardware", return_value={"cpu": "mock", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
                mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1", "machine": "amd64"}),
                mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
            ):
                ag = rs.WorkerAgent(
                    endurance,
                    binary=fake_bin,
                    master_addr="127.0.0.1:%d" % echo_port,
                    control_addr=srv.connect_addr,
                    secret_file=sec_path,
                    name="win-a",
                    work_dir=os.path.join(tmp, "w"),
                    poll_interval_s=0.05,
                    connect_timeout_s=30.0,
                    orphan_timeout_s=30.0,
                )
                orig_post = ag._client.post
                idle_seen = threading.Event()
                pre_idle_faults = iter([rs.ControlProtocolError("bad mac 1"), OSError("reset 1")])
                post_idle_faults = iter([rs.ControlProtocolError("bad mac 2")])

                def wrap_post(path, payload, timeout_s=15.0):
                    if path == "/v1/poll":
                        if not idle_seen.is_set():
                            act = next(pre_idle_faults, None)
                            if act is not None:
                                raise act
                        else:
                            act = next(post_idle_faults, None)
                            if act is not None:
                                raise act
                    st, resp = orig_post(path, payload, timeout_s=timeout_s)
                    if path == "/v1/poll" and st == 200 and isinstance(resp.get("command"), dict):
                        if resp["command"].get("op") == "idle_snapshot":
                            idle_seen.set()
                    return st, resp

                ag._client.post = wrap_post  # type: ignore[method-assign]
                th = threading.Thread(target=ag.run, daemon=True)
                th.start()
                self.assertEqual(srv.wait_for_agents(1, timeout_s=30.0), ["win-a"])
                snap = srv.dispatch_command("win-a", "idle_snapshot", {}, timeout_s=30.0)["result"]
                self.assertEqual(snap["skipped_polls_verify"], 1)
                self.assertEqual(snap["skipped_polls_transport"], 1)
                sh_res = srv.dispatch_command("win-a", "shutdown", {}, timeout_s=30.0)["result"]
                self.assertEqual(sh_res["skipped_polls_verify"], 2)
                self.assertEqual(sh_res["skipped_polls_transport"], 1)
                th.join(timeout=15.0)
                self.assertFalse(th.is_alive())
                meta = srv.worker_metadata()
                self.assertEqual(meta[0]["skipped_polls_verify"], 2)
                self.assertEqual(meta[0]["skipped_polls_transport"], 1)
        finally:
            if srv is not None:
                srv.stop()
            echo_close()
            shutil.rmtree(tmp, ignore_errors=True)

        # Part 3: cmd_soak writes shutdown-phase counters into record["remote_workers"] and fails all_passed
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")
            out_json = os.path.join(tmp, "soak_cnt_record.json")

            class _FakeSkipSrv:
                def dispatch_command(self, wname, op, _payload=None, timeout_s=120.0):
                    if op == "idle_snapshot":
                        return {
                            "ok": True,
                            "result": {
                                "samples": [],
                                "idle_disk_snapshot": {"sandbox_entries": ["cache", ".locks"], "worker_cache_bytes": 10, "cache_tmp": [], "locks": []},
                                "skipped_polls_verify": 0,
                                "skipped_polls_transport": 1 if wname == "win-a" else 0,
                            },
                        }
                    if op == "shutdown":
                        return {
                            "ok": True,
                            "result": {
                                "leftover_pids": [],
                                "leftover_task_trees": [],
                                "skipped_polls_verify": 2 if wname == "win-a" else 0,
                                "skipped_polls_transport": 3 if wname == "win-a" else 0,
                            },
                        }
                    return {"ok": True, "result": {}}

                def worker_metadata(self):
                    return [{"name": "win-a"}, {"name": "win-b"}]

                def registered_workers(self):
                    return ["win-a", "win-b"]

                def mark_soak_started(self, _t0):
                    return

                def stop(self):
                    return

            patches = self._run_common_soak_mocks(fake_bin)
            with patches[0], patches[1], patches[2], patches[3], patches[4], patches[5], patches[6]:
                cl = self._make_mock_remote_cluster(tmp, fake_bin, sec_path, ["win-a", "win-b"])
                cl.control_server = _FakeSkipSrv()
                cl.worker_names = ["win-a", "win-b"]
                ap = endurance.build_parser()
                ns = ap.parse_args(
                    [
                        "soak",
                        "--bin",
                        fake_bin,
                        "--master-only",
                        "--secret-file",
                        sec_path,
                        "--expect-workers",
                        "win-a,win-b",
                        "--workers",
                        "2",
                        "--duration",
                        "1s",
                        "--sample-interval",
                        "0.5s",
                        "--fault-scale",
                        "0.01",
                        "--load-scale",
                        "0.1",
                        "--work-dir",
                        os.path.join(tmp, "work"),
                        "--out",
                        out_json,
                    ]
                )
                with mock.patch.object(rs, "create_remote_soak_cluster", return_value=cl):
                    rc_soak = endurance.cmd_soak(ns)
            self.assertEqual(rc_soak, 1)
            with open(out_json, encoding="utf-8") as rf:
                rec = json.load(rf)
            self.assertFalse(rec["all_passed"])
            self.assertEqual(rec["soak"].get("remote_verify_failures"), {"win-a": 2})
            by_name = {w["name"]: w for w in rec["remote_workers"]}
            self.assertEqual(by_name["win-a"]["skipped_polls_verify"], 2)
            self.assertEqual(by_name["win-a"]["skipped_polls_transport"], 3)
            self.assertEqual(by_name["win-b"]["skipped_polls_verify"], 0)
            self.assertEqual(by_name["win-b"]["skipped_polls_transport"], 0)

    def test_n2_run_soak_startup_cleanup_on_keyboard_interrupt_and_sampler_error(self):
        rs = endurance.remote_soak
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")

            # Case A: KeyboardInterrupt during cluster.start() wait_for_agents stops master + registered workers and deletes sc_dir
            patches = self._run_common_soak_mocks(fake_bin)
            with patches[0], patches[1], patches[2], patches[3], patches[4], patches[5], patches[6]:
                cl = self._make_mock_remote_cluster(tmp, fake_bin, sec_path, ["win-a", "win-b"])
                shutdown_dispatched = []
                stop_master_calls = []

                class _StartupSrv:
                    def registered_workers(self):
                        return ["win-a"]

                    def dispatch_command(self, wname, op, _payload=None, timeout_s=120.0):
                        if op == "shutdown":
                            shutdown_dispatched.append(wname)
                            return {"ok": True, "result": {"leftover_pids": [], "leftover_task_trees": [], "skipped_polls_verify": 0, "skipped_polls_transport": 0}}
                        return {"ok": True, "result": {}}

                    def worker_metadata(self):
                        return [{"name": "win-a"}]

                    def stop(self):
                        return

                cl.control_server = _StartupSrv()
                cl.worker_names = []  # wait_for_agents has not completed yet

                def _abort_start():
                    raise KeyboardInterrupt("user aborted during wait_for_agents")

                cl.start = _abort_start  # type: ignore[method-assign]
                cl.stop_master = lambda reason="final_stop": stop_master_calls.append(reason) or {}  # type: ignore[method-assign]

                work_a = os.path.join(tmp, "work-abort")
                os.makedirs(work_a, exist_ok=True)
                ns_a = endurance.build_parser().parse_args(
                    [
                        "soak",
                        "--bin",
                        fake_bin,
                        "--master-only",
                        "--secret-file",
                        sec_path,
                        "--expect-workers",
                        "win-a,win-b",
                        "--workers",
                        "2",
                        "--duration",
                        "1s",
                        "--work-dir",
                        work_a,
                    ]
                )
                # Exercise run_soak directly with cl via create_remote_soak_cluster patch
                with mock.patch.object(rs, "create_remote_soak_cluster", return_value=cl):
                    with self.assertRaises(KeyboardInterrupt):
                        endurance.run_soak(
                            ns_a,
                            work_a,
                            {
                                "duration_s": 1.0,
                                "sample_interval_s": 0.5,
                                "fault_scale": 0.01,
                                "load_scale": 0.1,
                                "workers": 2,
                                "slots": 2,
                                "max_queue_size": 8,
                                "blob_store_mb": 256,
                                "blob_cache_mb": 128,
                                "master_only": True,
                                "master_listen": "127.0.0.1:0",
                                "control_listen": "127.0.0.1:0",
                                "secret_file": sec_path,
                                "expect_workers": ["win-a", "win-b"],
                                "register_timeout_s": 10.0,
                            },
                        )
                self.assertEqual(shutdown_dispatched, ["win-a"])
                self.assertEqual(stop_master_calls, ["final_stop"])
                self.assertFalse(os.path.exists(os.path.join(work_a, "soak")))

                # Case B: Exception in BackgroundSampler.start after cluster.start runs full teardown & writes record with run_error
                cl_b = self._make_mock_remote_cluster(tmp, fake_bin, sec_path, ["win-a", "win-b"])
                stop_b_calls = []

                class _SamplerFailSrv:
                    def registered_workers(self):
                        return ["win-a", "win-b"]

                    def dispatch_command(self, wname, op, _payload=None, timeout_s=120.0):
                        if op == "idle_snapshot":
                            return {"ok": True, "result": {"samples": [], "idle_disk_snapshot": {"sandbox_entries": ["cache"], "worker_cache_bytes": 10, "cache_tmp": [], "locks": []}}}
                        if op == "shutdown":
                            return {"ok": True, "result": {"leftover_pids": [], "leftover_task_trees": []}}
                        return {"ok": True, "result": {}}

                    def worker_metadata(self):
                        return [{"name": "win-a"}, {"name": "win-b"}]

                    def mark_soak_started(self, _t0):
                        return

                    def stop(self):
                        return

                cl_b.control_server = _SamplerFailSrv()
                cl_b.worker_names = ["win-a", "win-b"]
                orig_stop_b = cl_b.stop

                def _spy_stop_b():
                    stop_b_calls.append(True)
                    orig_stop_b()

                cl_b.stop = _spy_stop_b  # type: ignore[method-assign]
                out_b = os.path.join(tmp, "sampler_err_record.json")
                ns_b = endurance.build_parser().parse_args(
                    [
                        "soak",
                        "--bin",
                        fake_bin,
                        "--master-only",
                        "--secret-file",
                        sec_path,
                        "--expect-workers",
                        "win-a,win-b",
                        "--workers",
                        "2",
                        "--duration",
                        "1s",
                        "--sample-interval",
                        "0.5s",
                        "--work-dir",
                        os.path.join(tmp, "work-b"),
                        "--out",
                        out_b,
                    ]
                )
                with (
                    mock.patch.object(rs, "create_remote_soak_cluster", return_value=cl_b),
                    mock.patch.object(endurance.BackgroundSampler, "start", side_effect=ValueError("bad ps output")),
                ):
                    rc_b = endurance.cmd_soak(ns_b)
                self.assertEqual(rc_b, 1)
                self.assertEqual(stop_b_calls, [True])
                self.assertTrue(os.path.isfile(out_b))
                with open(out_b, encoding="utf-8") as rf:
                    rec_b = json.load(rf)
                self.assertFalse(rec_b["all_passed"])
                self.assertIn("bad ps output", rec_b["soak"].get("run_error") or "")

    def test_n3_per_source_cap_and_total_request_deadline(self):
        rs = endurance.remote_soak
        key = rs.derive_control_key(secrets.token_hex(32))
        # Part A: per-source cap (2) triggers 503 before global cap (4) fills
        srv = rs.SoakControlServer(
            "127.0.0.1:0",
            key,
            expected_workers=["win-a"],
            expected_count=1,
            sample_interval_s=5.0,
            handler_timeout_s=30.0,
            max_concurrent_connections=4,
            max_concurrent_per_source=2,
        )
        # Part B: cumulative deadline covers both header trickle and body trickle together
        srv_dl = rs.SoakControlServer(
            "127.0.0.1:0",
            key,
            expected_workers=["win-a"],
            expected_count=1,
            sample_interval_s=5.0,
            handler_timeout_s=0.6,
            max_concurrent_connections=4,
            max_concurrent_per_source=4,
        )
        socks = []
        try:
            for _ in range(2):
                s = socket.create_connection(("127.0.0.1", srv.port), timeout=5.0)
                s.sendall(b"POST /v1/poll HTTP/1.1\r\nHost: 127.0.0.1\r\n")
                socks.append(s)

            wait_end = time.monotonic() + 5.0
            while srv.active_connections < 2 and time.monotonic() < wait_end:
                time.sleep(0.01)
            self.assertEqual(srv.active_connections, 2)
            self.assertEqual(srv.active_connections_by_source.get("127.0.0.1"), 2)

            s3 = socket.create_connection(("127.0.0.1", srv.port), timeout=5.0)
            socks.append(s3)
            s3.sendall(b"POST /v1/poll HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}")
            self.assertIn(b"503", s3.recv(1024))

            # Another source IP is not blocked while 127.0.0.1 holds all per-source slots
            self.assertTrue(srv._try_acquire_conn_slot("192.0.2.50"))
            srv._release_conn_slot("192.0.2.50")
            self.assertFalse(srv._try_acquire_conn_slot("127.0.0.1"))

            def assert_trickle_aborts(initial_bytes: bytes, max_ticks: int = 200):
                t0 = time.monotonic()
                st = socket.create_connection(("127.0.0.1", srv_dl.port), timeout=5.0)
                socks.append(st)
                st.settimeout(5.0)
                st.sendall(initial_bytes)
                aborted = False
                for _ in range(max_ticks):
                    try:
                        st.sendall(b"a")
                    except (TimeoutError, socket.timeout) as exc:
                        self.fail("unexpected client send timeout: %s" % (exc,))
                    except OSError:
                        aborted = True
                        break
                    time.sleep(0.15)
                if not aborted:
                    st.settimeout(0.25)
                    try:
                        tail = st.recv(1024)
                        if tail == b"":
                            aborted = True
                    except (TimeoutError, socket.timeout):
                        aborted = False
                    except OSError:
                        aborted = True
                elapsed = time.monotonic() - t0
                print("test_n3 trickle closed=%s after %.3fs" % (aborted, elapsed), flush=True)
                try:
                    st.close()
                except OSError:
                    pass
                self.assertTrue(aborted, "server did not close trickling request by deadline")
                self.assertGreaterEqual(elapsed, 0.45, "connection closed before 0.6s deadline (%.3fs)" % elapsed)
                rel_end = time.monotonic() + 30.0
                while srv_dl.active_connections > 0 and time.monotonic() < rel_end:
                    time.sleep(0.02)
                self.assertEqual(srv_dl.active_connections, 0)

            # Trickling header bytes (0.15s per byte < 0.6s deadline, up to 30s of ticks)
            assert_trickle_aborts(b"POST /v1/poll HTTP/1.1\r\nX-Pad: ")

            # Trickling body bytes after syntactically valid headers (Content-Length > max_ticks so body never completes)
            sig_placeholder = secrets.token_hex(32)
            hdrs = (
                "POST /v1/poll HTTP/1.1\r\n"
                "Host: 127.0.0.1\r\n"
                "Content-Length: 4096\r\n"
                "X-Soak-Worker: win-a\r\n"
                "X-Soak-Ts: %.3f\r\n"
                "X-Soak-Nonce: reqnonce123456\r\n"
                "X-Soak-Sig: %s\r\n\r\n"
                % (time.time(), sig_placeholder)
            ).encode("utf-8")
            assert_trickle_aborts(hdrs)
        finally:
            for s in socks:
                try:
                    s.close()
                except OSError:
                    pass
            srv_dl.stop()
            srv.stop()

    def test_r2_malformed_http_reply_counts_as_verify_skip(self):
        rs = endurance.remote_soak
        sec_text = secrets.token_hex(32)
        key = rs.derive_control_key(sec_text)

        def serve_raw_once(raw_reply: bytes):
            lsock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            lsock.bind(("127.0.0.1", 0))
            lsock.listen(2)
            lsock.settimeout(5.0)
            port = lsock.getsockname()[1]

            def _srv():
                try:
                    conn, _addr = lsock.accept()
                    with conn:
                        conn.settimeout(5.0)
                        RemoteSoakCryptoAndValidationTests._drain_http_post_request(conn)
                        conn.sendall(raw_reply)
                        try:
                            conn.shutdown(socket.SHUT_WR)
                            conn.settimeout(0.5)
                            conn.recv(64)
                        except OSError:
                            pass
                finally:
                    lsock.close()

            th = threading.Thread(target=_srv, daemon=True)
            th.start()
            return port, th

        # Part A: garbage status line and truncated chunked body both raise ControlProtocolError
        for raw_payload in (
            b"HELLO\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nab",
        ):
            port_bad, th_bad = serve_raw_once(raw_payload)
            client = rs.SignedControlClient("http://127.0.0.1:%d" % port_bad, "win-a", key)
            with self.assertRaises(rs.ControlProtocolError):
                client.post("/v1/poll", {"run_id": "run-r2"}, timeout_s=5.0)
            th_bad.join(timeout=5.0)
            self.assertFalse(th_bad.is_alive())

        # Part B: live WorkerAgent survives a garbage status line poll reply, counts verify skip, and completes shutdown
        (_echo_host, echo_port), echo_close = _start_echo_server()
        tmp = tempfile.mkdtemp(prefix="ox-r2-badhttp-")
        srv = None
        port_garbage = None
        th_garbage = None
        try:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(sec_text + "\n")
            fake_bin = os.path.join(tmp, "fake.bin")
            with open(fake_bin, "wb") as f:
                f.write(b"mock")
            srv = rs.SoakControlServer(
                "127.0.0.1:0",
                key,
                expected_workers=["win-a"],
                expected_count=1,
                sample_interval_s=60.0,
                max_concurrent_per_source=8,
            )
            port_garbage, th_garbage = serve_raw_once(b"HELLO\r\n\r\n")
            garbage_client = rs.SignedControlClient("http://127.0.0.1:%d" % port_garbage, "win-a", key)

            with (
                mock.patch.object(rs.WorkerAgent, "_start_worker", lambda s: 0),
                mock.patch.object(endurance, "sh", side_effect=self._mock_sh_for_fake_bin(fake_bin)),
                mock.patch.object(endurance, "check_free_space", return_value={"ok": True}),
                mock.patch.object(endurance, "hardware", return_value={"cpu": "mock", "cores": 4, "ram_bytes": 8 * endurance.GIB}),
                mock.patch.object(endurance, "os_info", return_value={"system": "MockOS", "release": "1", "machine": "amd64"}),
                mock.patch.object(endurance, "windows_realtime_av_enabled", return_value=False),
            ):
                ag = rs.WorkerAgent(
                    endurance,
                    binary=fake_bin,
                    master_addr="127.0.0.1:%d" % echo_port,
                    control_addr=srv.connect_addr,
                    secret_file=sec_path,
                    name="win-a",
                    work_dir=os.path.join(tmp, "w"),
                    poll_interval_s=0.05,
                    connect_timeout_s=30.0,
                    orphan_timeout_s=30.0,
                )
                orig_post = ag._client.post
                first_poll_done = threading.Event()
                lock_flag = threading.Lock()
                injected = [False]

                def route_first_poll_to_garbage(path, payload, timeout_s=15.0):
                    do_bad = False
                    if path == "/v1/poll":
                        with lock_flag:
                            if not injected[0]:
                                injected[0] = True
                                do_bad = True
                    if do_bad:
                        try:
                            return garbage_client.post(path, payload, timeout_s=5.0)
                        finally:
                            first_poll_done.set()
                    return orig_post(path, payload, timeout_s=timeout_s)

                ag._client.post = route_first_poll_to_garbage  # type: ignore[method-assign]
                rc_box = []
                th_ag = threading.Thread(target=lambda: rc_box.append(ag.run()), daemon=True)
                th_ag.start()
                self.assertEqual(srv.wait_for_agents(1, timeout_s=30.0), ["win-a"])
                self.assertTrue(first_poll_done.wait(timeout=10.0))
                sh_res = srv.dispatch_command("win-a", "shutdown", {}, timeout_s=30.0)["result"]
                th_ag.join(timeout=15.0)
                self.assertFalse(th_ag.is_alive())
                self.assertEqual(rc_box, [0])
                self.assertEqual(sh_res["skipped_polls_verify"], 1)
                self.assertEqual(srv.worker_metadata()[0]["skipped_polls_verify"], 1)
        finally:
            if th_garbage is not None:
                th_garbage.join(timeout=5.0)
            if srv is not None:
                srv.stop()
            echo_close()
            shutil.rmtree(tmp, ignore_errors=True)

    def test_worker_agent_and_master_dirs_enforce_posix_0700(self):
        rs = endurance.remote_soak
        tmp = tempfile.mkdtemp(prefix="ox-remote-soak-perm-")
        try:
            fake_bin = os.path.join(tmp, "oxideswarm.exe" if os.name == "nt" else "oxideswarm")
            with open(fake_bin, "wb") as bf:
                bf.write(b"dummy")
            sec_path = os.path.join(tmp, "cluster.secret")
            with open(sec_path, "w", encoding="utf-8") as sf:
                sf.write(secrets.token_hex(32) + "\n")
            if os.name != "nt":
                os.chmod(sec_path, 0o600)

            real_chmod = os.chmod
            chmod_modes = {}

            def _record_chmod(path, mode, *args, **kwargs):
                chmod_modes[os.path.abspath(path)] = mode
                if os.name != "nt":
                    real_chmod(path, mode, *args, **kwargs)

            with (
                mock.patch.object(rs, "_is_posix_host", return_value=True),
                mock.patch.object(rs.os, "chmod", side_effect=_record_chmod),
            ):
                ag = rs.WorkerAgent(
                    endurance,
                    binary=fake_bin,
                    master_addr="127.0.0.1:18088",
                    control_addr="127.0.0.1:18501",
                    secret_file=sec_path,
                    name="win-a",
                    workspaces=True,
                    work_dir=os.path.join(tmp, "worker"),
                )
                worker_dirs = (
                    ag.work_root,
                    ag.home_dir,
                    ag.ox_home,
                    ag.tmp_dir,
                    ag.sandbox_dir,
                    ag.workspace_dir,
                )
                for d in worker_dirs:
                    self.assertTrue(os.path.isdir(d), f"missing worker dir: {d}")
                    self.assertEqual(chmod_modes.get(os.path.abspath(d)), 0o700, f"expected 0o700 on {d}")
                    if os.name != "nt":
                        self.assertEqual(stat.S_IMODE(os.stat(d).st_mode), 0o700)

                cl = self._make_mock_remote_cluster(tmp, fake_bin, sec_path, ["win-a"])
                cl.state_dir = os.path.join(cl.workdir, "master-state")
                fake_proc = mock.Mock()
                fake_proc.pid = 424242
                fake_proc.poll.return_value = None

                def _fake_spawn(_name, _role, _args, new_group=True):
                    with open(os.path.join(cl.workdir, "master.port"), "w", encoding="utf-8") as pf:
                        pf.write("127.0.0.1:18088\n")
                    with open(os.path.join(cl.workdir, "dash.port"), "w", encoding="utf-8") as df:
                        df.write("127.0.0.1:18089\n")
                    return fake_proc, io.StringIO()

                with mock.patch.object(cl, "_spawn_role_proc", side_effect=_fake_spawn):
                    cl._start_master_locked()

                master_dirs = (
                    cl.workdir,
                    cl.state_dir,
                    cl.blob_dir,
                    os.path.join(cl.workdir, "home-client"),
                    os.path.join(cl.workdir, "home-client", "tmp"),
                    os.path.join(cl.workdir, "home-client", "oxideswarm"),
                    os.path.join(cl.workdir, "home-secret"),
                    os.path.join(cl.workdir, "home-secret", "tmp"),
                    os.path.join(cl.workdir, "home-secret", "oxideswarm"),
                )
                for d in master_dirs:
                    self.assertTrue(os.path.isdir(d), f"missing master dir: {d}")
                    self.assertEqual(chmod_modes.get(os.path.abspath(d)), 0o700, f"expected 0o700 on {d}")
                    if os.name != "nt":
                        self.assertEqual(stat.S_IMODE(os.stat(d).st_mode), 0o700)
        finally:
            shutil.rmtree(tmp, ignore_errors=True)


@unittest.skipUnless(
    os.environ.get("OXIDESWARM_TEST_BIN"),
    "set OXIDESWARM_TEST_BIN to run the real-binary two-worker-agent loopback soak test",
)
class RemoteSoakRealBinaryTests(unittest.TestCase):
    def test_remote_soak_two_worker_agents_real_binary(self):
        binary = os.path.abspath(os.environ["OXIDESWARM_TEST_BIN"])
        self.assertTrue(os.path.isfile(binary), "missing OXIDESWARM_TEST_BIN: %s" % binary)
        base_root = os.environ.get("OXIDESWARM_TEST_ROOT")
        test_root = tempfile.mkdtemp(prefix="ox-remote-soak-e2e-", dir=base_root or None)
        master_proc = None
        worker_procs = []
        try:
            home_dir = os.path.join(test_root, "home")
            tmp_dir = os.path.join(test_root, "tmp")
            work_master = os.path.join(test_root, "work-master")
            work_a = os.path.join(test_root, "work-win-a")
            work_b = os.path.join(test_root, "work-win-b")
            for d in (
                test_root,
                home_dir,
                os.path.join(home_dir, ".oxideswarm"),
                tmp_dir,
                work_master,
                work_a,
                work_b,
            ):
                os.makedirs(d, exist_ok=True)
                if os.name != "nt":
                    os.chmod(d, 0o700)

            secret_path = os.path.join(test_root, "run.secret")
            secret_text = secrets.token_hex(32)
            with open(secret_path, "w", encoding="utf-8") as f:
                f.write(secret_text + "\n")
            if os.name != "nt":
                os.chmod(secret_path, 0o600)

            master_port_file = os.path.join(test_root, "master.port")
            control_port_file = os.path.join(test_root, "control.port")
            out_json = os.path.join(test_root, "remote_soak_record.json")

            child_env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith("RUSTY_GRID_") and not k.startswith("OXIDESWARM_")
            }
            child_env.update(
                {
                    "HOME": home_dir,
                    "USERPROFILE": home_dir,
                    "OXIDESWARM_HOME": os.path.join(home_dir, ".oxideswarm"),
                    "TEMP": tmp_dir,
                    "TMP": tmp_dir,
                    "TMPDIR": tmp_dir,
                    "PYTHONUNBUFFERED": "1",
                }
            )

            master_cmd = [
                sys.executable,
                "-u",
                SCRIPT,
                "soak",
                "--bin",
                binary,
                "--worker-python",
                sys.executable,
                "--master-only",
                "--master-listen",
                "127.0.0.1:0",
                "--master-port-file",
                master_port_file,
                "--control-listen",
                "127.0.0.1:0",
                "--control-port-file",
                control_port_file,
                "--secret-file",
                secret_path,
                "--expect-workers",
                "win-a,win-b",
                "--workers",
                "2",
                "--slots",
                "4",
                "--max-queue-size",
                "8",
                "--blob-store-mb",
                "512",
                "--blob-cache-mb",
                "256",
                "--duration",
                "250s",
                "--fault-scale",
                "0.03",
                "--load-scale",
                "0.1",
                "--sample-interval",
                "1s",
                "--register-timeout",
                "60s",
                "--work-dir",
                work_master,
                "--out",
                out_json,
            ]
            master_proc = subprocess.Popen(
                master_cmd,
                env=child_env,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                encoding="utf-8",
                errors="replace",
            )

            deadline = time.monotonic() + 30.0
            master_addr = ""
            control_addr = ""
            while time.monotonic() < deadline:
                if master_proc.poll() is not None:
                    out_txt = master_proc.stdout.read() if master_proc.stdout else ""
                    self.fail("master soak exited early (%s):\n%s" % (master_proc.returncode, out_txt))
                if os.path.isfile(master_port_file) and os.path.isfile(control_port_file):
                    with open(master_port_file, encoding="utf-8") as mpf:
                        mtxt = mpf.read().strip()
                    with open(control_port_file, encoding="utf-8") as cpf:
                        ctxt = cpf.read().strip()
                    if mtxt and ctxt:
                        master_addr = mtxt
                        control_addr = ctxt
                        break
                time.sleep(0.1)
            self.assertTrue(master_addr and control_addr, "master/control port files not published in time")

            for wname, wdir in (("win-a", work_a), ("win-b", work_b)):
                wcmd = [
                    sys.executable,
                    "-u",
                    SCRIPT,
                    "worker-agent",
                    "--bin",
                    binary,
                    "--master",
                    master_addr,
                    "--control",
                    control_addr,
                    "--secret-file",
                    secret_path,
                    "--name",
                    wname,
                    "--slots",
                    "4",
                    "--blob-cache-mb",
                    "256",
                    "--sample-interval",
                    "1s",
                    "--poll-interval",
                    "0.25",
                    "--work-dir",
                    wdir,
                ]
                wp = subprocess.Popen(
                    wcmd,
                    env=child_env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                )
                worker_procs.append((wname, wp))

            master_out, _ = master_proc.communicate(timeout=420.0)
            worker_outputs = []
            for wname, wp in worker_procs:
                wout, _ = wp.communicate(timeout=60.0)
                worker_outputs.append((wname, wp.returncode, wout))

            raw_text = ""
            rec = None
            if os.path.isfile(out_json):
                with open(out_json, encoding="utf-8") as rf:
                    raw_text = rf.read()
                rec = json.loads(raw_text)

            diag = ""
            if rec is not None:
                soak_obj = rec.get("soak") or {}
                diag = "\nfault_errors=%s\npass_checks=%s" % (
                    json.dumps(soak_obj.get("fault_errors") or [], indent=2),
                    json.dumps(soak_obj.get("pass_checks") or {}, indent=2),
                )
            worker_diag = "".join("\n[%s rc=%s] %s" % (wn, rc, wo[-500:]) for wn, rc, wo in worker_outputs)
            for wname, rc, wout in worker_outputs:
                self.assertEqual(rc, 0, "worker-agent %s failed:\n%s" % (wname, wout))

            self.assertTrue(os.path.isfile(out_json), "missing output record JSON:\n%s%s" % (master_out, worker_diag))
            self.assertIsNotNone(rec)
            endurance.assert_record_private(raw_text, forbidden=[secret_text, test_root, secret_path])
            self.assertTrue(rec["parameters"].get("master_only"))
            self.assertEqual([w["name"] for w in rec["remote_workers"]], ["win-a", "win-b"])

            checks = rec["soak"]["pass_checks"]
            for cname in (
                "1_accounting",
                "2_resource_plateau",
                "5_clean_stop",
                "6_fault_injection",
            ):
                self.assertTrue(checks[cname]["passed"], "%s failed: %s\nmaster_out:\n%s%s%s" % (cname, checks[cname], master_out, diag, worker_diag))

            c4 = checks["4_probe_p99"]
            self.assertEqual(c4.get("ok_probes"), c4.get("total_probes"), "probe failures: %s" % (c4,))
            print("NOTE: 4_probe_p99 = %s" % json.dumps(c4), flush=True)

            c3 = checks["3_disk_and_journal"]
            self.assertTrue(c3["blob_store_ok"], "blob_store_ok failed: %s" % (c3,))
            self.assertTrue(c3["worker_cache_ok"], "worker_cache_ok failed: %s" % (c3,))
            self.assertTrue(c3["journal_compaction_ok"], "journal_compaction_ok failed: %s" % (c3,))
            self.assertEqual(c3["unexpected_sandbox_entries"], {}, "unexpected_sandbox_entries: %s" % (c3,))
            non_part_leftovers = {}
            for key, entries in (c3.get("tmp_leftovers") or {}).items():
                if key.endswith("_cache_tmp"):
                    bad_entries = [name for name in entries if not str(name).endswith(".part")]
                else:
                    bad_entries = list(entries)
                if bad_entries:
                    non_part_leftovers[key] = bad_entries
            self.assertEqual(non_part_leftovers, {}, "unexpected non-.part leftovers: %s" % (non_part_leftovers,))
            # In oxideswarm <= 0.4.4, BlobCache::open keeps tmp/*.part newer than STALE_TMP_AGE (24h)
            # after a hard worker_kill mid-write; 3_disk_and_journal must still catch and fail on it.
            only_worker_kill_part = (
                (not c3["passed"])
                and bool(c3.get("tmp_leftovers"))
                and (not non_part_leftovers)
            )
            if only_worker_kill_part:
                self.assertEqual(master_proc.returncode, 1, "strict harness must exit 1 on tmp_leftovers:\n%s" % (master_out,))
                self.assertFalse(rec["all_passed"])
                print(
                    "NOTE: caught v0.4.4 BlobCache STALE_TMP_AGE .part leftover on worker_kill: %s"
                    % (c3["tmp_leftovers"],),
                    flush=True,
                )
            else:
                self.assertTrue(c3["passed"], "3_disk_and_journal failed: %s%s" % (c3, diag))
                expect_all_passed = bool(c4.get("passed"))
                self.assertEqual(bool(rec["all_passed"]), expect_all_passed, json.dumps(checks, indent=2))
                self.assertEqual(
                    master_proc.returncode,
                    0 if expect_all_passed else 1,
                    "unexpected master soak exit code:\n%s%s%s" % (master_out, diag, worker_diag),
                )
                if expect_all_passed:
                    print("NOTE: all 6/6 D3 checks passed cleanly", flush=True)
                else:
                    print("NOTE: 5/6 functional D3 checks passed; 4_probe_p99 ratio=%s under host load" % (c4.get("ratio"),), flush=True)

            self.assertGreaterEqual(rec["soak"]["master_audit"]["task_api_snapshots"], 1)
            kinds_seen = {e["kind"] for e in rec["soak"]["faults_executed"]}
            self.assertEqual(kinds_seen, {"worker_kill", "link_cut", "queue_burst", "master_restart"})

            seen_procs = set()
            seen_dirs = set()
            for row in rec["soak"]["samples"]:
                seen_procs.update(row.get("processes", {}).keys())
                seen_dirs.update(row.get("dirs", {}).keys())
            self.assertIn("master", seen_procs)
            self.assertIn("worker_win-a", seen_procs)
            self.assertIn("worker_win-b", seen_procs)
            self.assertIn("worker_cache_win-a_bytes", seen_dirs)
            self.assertIn("worker_cache_win-b_bytes", seen_dirs)
        finally:
            if master_proc is not None:
                if master_proc.poll() is None:
                    master_proc.kill()
                    master_proc.wait(timeout=5.0)
                if master_proc.stdout is not None:
                    master_proc.stdout.close()
            for _wname, wp in worker_procs:
                if wp.poll() is None:
                    wp.kill()
                    wp.wait(timeout=5.0)
                if wp.stdout is not None:
                    wp.stdout.close()
            shutil.rmtree(test_root, ignore_errors=True)


class EnduranceCiWorkflowTests(unittest.TestCase):
    """Static checks for TEST-26 scheduled/dispatch `endurance` job in .github/workflows/ci.yml."""

    @staticmethod
    def _extract_endurance_block():
        ci_path = os.path.join(HERE, "..", ".github", "workflows", "ci.yml")
        with open(ci_path, encoding="utf-8") as f:
            lines = f.read().splitlines()
        start = None
        for idx, ln in enumerate(lines):
            if ln.strip() == "endurance:" and ln.startswith("  "):
                start = idx
                break
        if start is None:
            raise AssertionError("endurance job block not found in .github/workflows/ci.yml")
        end = len(lines)
        for idx in range(start + 1, len(lines)):
            ln = lines[idx]
            if ln and not ln.startswith("  #") and re.match(r"^  [a-zA-Z0-9_-]+:\s*$", ln):
                end = idx
                break
        return "\n".join(lines[start:end])

    def test_endurance_ci_job_schedule_dispatch_pins_and_commands(self):
        block = self._extract_endurance_block()
        self.assertIn("if: github.event_name == 'schedule' || github.event_name == 'workflow_dispatch'", block)
        self.assertIn("runs-on: ubuntu-latest", block)

        uses_lines = [ln.strip() for ln in block.splitlines() if "uses:" in ln]
        self.assertGreaterEqual(len(uses_lines), 5)
        for uline in uses_lines:
            self.assertRegex(
                uline,
                r"uses:\s+[^@\s]+@[0-9a-f]{40}\s+#\s+v?[0-9]",
                msg="expected 40-hex pinned SHA + tag comment in %s" % uline,
            )

        self.assertIn("--scenarios T1,T2,T4,T6,T7,T8", block)
        self.assertIn("--t1-sizes-gib 1", block)
        self.assertIn("--t2-files 20000", block)
        self.assertRegex(block, r"endurance\.py\s+soak\b")
        self.assertIn("--duration 45m", block)
        self.assertIn("--probe-interval 6s", block)
        self.assertRegex(block, r"if:\s*always\(\)\s*\n\s*uses:\s*actions/upload-artifact@[0-9a-f]{40}\s+#")


class Bug141RemoteSoakIoTests(unittest.TestCase):
    def test_load_secret_file_rejects_trailing_sep_oversize_and_links(self):
        rs = endurance.remote_soak
        with tempfile.TemporaryDirectory() as tmp:
            sec_val = secrets.token_hex(32)
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(sec_val + "\n")

            with self.assertRaises(ValueError):
                rs.load_secret_file(sec_path + os.sep)

            huge_sec = os.path.join(tmp, "huge.secret")
            with open(huge_sec, "wb") as f:
                f.write((sec_val + "\n").encode("ascii") + b"# " + b"A" * (64 * 1024 + 128) + b"\n")
            with self.assertRaises(ValueError):
                rs.load_secret_file(huge_sec)

            if os.name == "nt":
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                out_sec = os.path.join(outside, "run.secret")
                with open(out_sec, "w", encoding="utf-8") as f:
                    f.write(sec_val + "\n")
                junc = os.path.join(tmp, "junc_dir")
                res = subprocess.run(
                    ["cmd.exe", "/C", "mklink", "/J", junc, outside],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                with self.assertRaises(ValueError):
                    rs.load_secret_file(os.path.join(junc, "run.secret"))
            else:
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                out_sec = os.path.join(outside, "run.secret")
                with open(out_sec, "w", encoding="utf-8") as f:
                    f.write(sec_val + "\n")
                os.chmod(out_sec, 0o600)

                sym_sec = os.path.join(tmp, "sym.secret")
                os.symlink(out_sec, sym_sec)
                with self.assertRaises(ValueError):
                    rs.load_secret_file(sym_sec)

                sym_dir = os.path.join(tmp, "sym_dir")
                os.symlink(outside, sym_dir)
                with self.assertRaises(ValueError):
                    rs.load_secret_file(os.path.join(sym_dir, "run.secret"))

                if hasattr(os, "mkfifo"):
                    fifo = os.path.join(tmp, "sec.fifo")
                    os.mkfifo(fifo)
                    with self.assertRaises(ValueError):
                        rs.load_secret_file(fifo)

    def test_control_server_port_file_rejects_dir_trailing_sep_and_links(self):
        rs = endurance.remote_soak
        key = rs.derive_control_key(secrets.token_hex(32))
        with tempfile.TemporaryDirectory() as tmp:
            ok_pf = os.path.join(tmp, "nested", "ctrl.port")
            srv_ok = rs.SoakControlServer("127.0.0.1:0", key, expected_count=1, port_file=ok_pf)
            try:
                with open(ok_pf, encoding="utf-8") as f:
                    self.assertEqual(f.read().strip(), srv_ok.connect_addr)
            finally:
                srv_ok.stop()

            adir = os.path.join(tmp, "adir")
            os.makedirs(adir)
            for bad_pf in (adir, os.path.join(tmp, "bad.port") + os.sep):
                with self.assertRaises(ValueError):
                    rs.SoakControlServer("127.0.0.1:0", key, expected_count=1, port_file=bad_pf)

            if os.name == "nt":
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                junc = os.path.join(tmp, "junc_pf")
                res = subprocess.run(
                    ["cmd.exe", "/C", "mklink", "/J", junc, outside],
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                with self.assertRaises(ValueError):
                    rs.SoakControlServer(
                        "127.0.0.1:0", key, expected_count=1, port_file=os.path.join(junc, "ctrl.port")
                    )
                self.assertFalse(os.path.exists(os.path.join(outside, "ctrl.port")))
            else:
                outside = os.path.join(tmp, "outside")
                os.makedirs(outside)
                sentinel = os.path.join(outside, "sentinel.txt")
                with open(sentinel, "w", encoding="utf-8") as f:
                    f.write("keep")
                sym_pf = os.path.join(tmp, "sym.port")
                os.symlink(sentinel, sym_pf)
                with self.assertRaises(ValueError):
                    rs.SoakControlServer("127.0.0.1:0", key, expected_count=1, port_file=sym_pf)
                with open(sentinel, encoding="utf-8") as f:
                    self.assertEqual(f.read(), "keep")

                sym_dir = os.path.join(tmp, "sym_pf_dir")
                os.symlink(outside, sym_dir)
                with self.assertRaises(ValueError):
                    rs.SoakControlServer(
                        "127.0.0.1:0", key, expected_count=1, port_file=os.path.join(sym_dir, "ctrl.port")
                    )
                self.assertFalse(os.path.exists(os.path.join(outside, "ctrl.port")))

    def test_start_worker_closes_log_on_popen_error_and_clears_state_on_early_exit(self):
        import gc
        import warnings

        rs = endurance.remote_soak
        with tempfile.TemporaryDirectory() as tmp:
            sec_path = os.path.join(tmp, "run.secret")
            with open(sec_path, "w", encoding="utf-8") as f:
                f.write(secrets.token_hex(32) + "\n")
            if os.name != "nt":
                os.chmod(sec_path, 0o600)
            w_root = os.path.join(tmp, "wroot")
            os.makedirs(w_root)

            agent = rs.WorkerAgent(
                endurance,
                binary=sys.executable,
                master_addr="127.0.0.1:18500",
                control_addr="127.0.0.1:18501",
                secret_file=sec_path,
                name="win-a",
                slots=1,
                work_dir=w_root,
            )
            agent._proxy = types.SimpleNamespace(bound_addr="127.0.0.1:18599")

            # 1. Popen OSError closes log_f without ResourceWarning or lingering lock.
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always", ResourceWarning)
                with mock.patch.object(rs.subprocess, "Popen", side_effect=OSError("spawn failed")):
                    with self.assertRaises(OSError):
                        agent._start_worker()
                gc.collect()
            rwarns = [w for w in caught if issubclass(w.category, ResourceWarning)]
            self.assertEqual(rwarns, [], [str(w.message) for w in rwarns])
            self.assertIsNone(agent._worker_proc)
            self.assertIsNone(agent._worker_log)

            # 2. Early process exit clears _worker_proc and _worker_log and closes log handle.
            orig_popen = rs.subprocess.Popen

            def _early_exit_popen(_args, **kwargs):
                return orig_popen(
                    [sys.executable, "-c", "import sys; print('boom-early'); sys.exit(3)"],
                    stdout=kwargs.get("stdout"),
                    stderr=kwargs.get("stderr"),
                )

            with mock.patch.object(rs.subprocess, "Popen", side_effect=_early_exit_popen):
                with self.assertRaises(RuntimeError) as ctx:
                    agent._start_worker()
            self.assertIn("boom-early", str(ctx.exception))
            self.assertIsNone(agent._worker_proc)
            self.assertIsNone(agent._worker_log)

    def test_symlinked_system_temp_root_allowed_while_nested_and_untrusted_links_refused(self):
        rs = endurance.remote_soak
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

            def _make_dir_link(link_path: str, target_path: str) -> None:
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

                sec_val = secrets.token_hex(32)
                real_sec = os.path.join(real_tmp, "run.secret")
                with open(real_sec, "w", encoding="utf-8") as f:
                    f.write(sec_val + "\n")
                if os.name != "nt":
                    os.chmod(real_sec, 0o600)

                outside_sec = os.path.join(outside, "run.secret")
                with open(outside_sec, "w", encoding="utf-8") as f:
                    f.write(sec_val + "\n")
                outside_sub_sec = os.path.join(outside_sub, "run.secret")
                with open(outside_sub_sec, "w", encoding="utf-8") as f:
                    f.write(sec_val + "\n")

                with mock.patch.object(rs.tempfile, "gettempdir", return_value=alias_tmp):
                    # Symlinked/junctioned system temp root works for secret load & atomic port writes.
                    alias_sec = os.path.join(alias_tmp, "run.secret")
                    loaded_path, loaded_sec = rs.load_secret_file(alias_sec)
                    self.assertEqual(loaded_path, os.path.abspath(alias_sec))
                    self.assertEqual(loaded_sec, sec_val)

                    alias_pf = os.path.join(alias_tmp, "ctrl.port")
                    rs._write_text_atomic_checked(alias_pf, "127.0.0.1:18501\n")
                    with open(os.path.join(real_tmp, "ctrl.port"), encoding="utf-8") as f:
                        self.assertEqual(f.read(), "127.0.0.1:18501\n")

                    alias_nested_pf = os.path.join(alias_tmp, "nested", "ctrl.port")
                    rs._write_text_atomic_checked(alias_nested_pf, "127.0.0.1:18502\n")
                    with open(os.path.join(real_tmp, "nested", "ctrl.port"), encoding="utf-8") as f:
                        self.assertEqual(f.read(), "127.0.0.1:18502\n")

                    # Untrusted nested link inside symlinked temp root (direct, missing sub, existing sub) is refused.
                    for bad_sec in (
                        os.path.join(alias_tmp, "evil_link", "run.secret"),
                        os.path.join(alias_tmp, "evil_link", "existing_sub", "run.secret"),
                        os.path.join(untrusted_link, "run.secret"),
                    ):
                        with self.assertRaises(ValueError):
                            rs.load_secret_file(bad_sec)

                    for bad_pf in (
                        os.path.join(alias_tmp, "evil_link", "p.port"),
                        os.path.join(alias_tmp, "evil_link", "missing_sub", "p.port"),
                        os.path.join(alias_tmp, "evil_link", "existing_sub", "p.port"),
                        os.path.join(untrusted_link, "p.port"),
                    ):
                        with self.assertRaises(ValueError):
                            rs._write_text_atomic_checked(bad_pf, "127.0.0.1:1\n")
                    self.assertFalse(os.path.exists(os.path.join(outside, "p.port")))
                    self.assertFalse(os.path.exists(os.path.join(outside, "missing_sub")))
                    self.assertFalse(os.path.exists(os.path.join(outside_sub, "p.port")))

                    if os.name != "nt":
                        sym_sec = os.path.join(real_tmp, "sym.secret")
                        os.symlink(outside_sec, sym_sec)
                        with self.assertRaises(ValueError):
                            rs.load_secret_file(os.path.join(alias_tmp, "sym.secret"))
            finally:
                if os.name == "nt":
                    for link_path in reversed(links_to_clean):
                        subprocess.run(["cmd.exe", "/C", "rmdir", link_path], capture_output=True)


class Bug158LogHandleAndTicketTests(unittest.TestCase):
    def test_spawn_closes_the_parent_log_handle_even_when_popen_fails(self) -> None:
        seen = []

        def popen(*_args, **kwargs):
            seen.append(kwargs["stdout"])
            if len(seen) % 2 == 0:
                raise OSError("spawn failed")
            return mock.MagicMock(pid=1)

        with tempfile.TemporaryDirectory() as td:
            cluster = endurance.EnduranceCluster(sys.executable, td, workers=1)
            soak = endurance.SoakCluster(sys.executable, td, workers=1)
            with mock.patch.object(endurance.subprocess, "Popen", side_effect=popen), \
                 mock.patch.object(soak, "_record_pid_start"):
                cluster._spawn("master", [])
                with self.assertRaises(OSError):
                    cluster._spawn("broken", [])
                soak._spawn_role_proc("worker0-1", "worker0", [])
                with self.assertRaises(OSError):
                    soak._spawn_role_proc("worker0-2", "worker0", [])
            self.assertEqual([log.closed for log in seen], [True] * 4)

    def test_master_ticket_file_is_read_with_a_bound(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            ticket = os.path.join(td, "ticket.txt")
            with open(ticket, "w", encoding="utf-8") as f:
                f.write("x" * (64 * 1024 + 1))
            with self.assertRaisesRegex(ValueError, "too large"):
                endurance.resolve_master_arg("@" + ticket)


class Test139ProbeDetailAndKeptLogsTests(unittest.TestCase):
    def test_probe_fault_pads_remain_unchanged(self) -> None:
        self.assertEqual(endurance.SOAK_PROBE_FAULT_PAD_S, 30.0)
        self.assertEqual(endurance.SOAK_PROBE_PRE_FAULT_PAD_S, 5.0)
        self.assertEqual(endurance.SOAK_MIN_PROBE_FAULT_PAD_S, 5.0)
        self.assertEqual(endurance.SOAK_MIN_PROBE_PRE_FAULT_PAD_S, 1.0)

    def test_enrich_probe_samples_populates_task_id_worker_and_tries(self) -> None:
        raw_probes = [
            {"t_s": 1.0, "latency_ms": 120.0, "ok": True, "rc": 0, "task_id": "t-ok", "worker": "w0", "tries": 1},
            {"t_s": 7.0, "latency_ms": 4200.0, "ok": True, "rc": 0, "task_id": "t-retried", "worker": "w1", "tries": 1},
            {"t_s": 13.0, "latency_ms": 3100.0, "ok": True, "rc": 0, "task_id": "t-evac", "worker": None, "tries": None},
            {"t_s": 19.0, "latency_ms": 2500.0, "ok": True, "rc": 0, "task_id": "t-audit-only", "worker": "w2", "tries": 1},
            {"t_s": 25.0, "latency_ms": 50.0, "ok": False, "rc": 1, "task_id": None, "worker": None, "tries": 0},
        ]
        master_stats = {
            "t-ok": {"retry_count": 0, "failover_count": 0, "evacuation_count": 0, "assigned_worker_id": "uuid-w0"},
            "t-retried": {"retry_count": 2, "failover_count": 1, "evacuation_count": 0, "assigned_worker_id": "uuid-w1"},
            "t-evac": {"retry_count": 0, "failover_count": 0, "evacuation_count": 1, "assigned_worker_id": "uuid-w2"},
        }
        master_audit = {
            "requeued_task_ids": ["t-audit-only"],
            "evacuated_task_ids": [],
        }
        enriched = endurance.enrich_probe_samples(
            raw_probes,
            master_task_stats=master_stats,
            master_audit=master_audit,
        )
        self.assertEqual(len(enriched), 5)
        self.assertEqual(enriched[0]["task_id"], "t-ok")
        self.assertEqual(enriched[0]["worker"], "w0")
        self.assertEqual(enriched[0]["tries"], 1)

        self.assertEqual(enriched[1]["task_id"], "t-retried")
        self.assertEqual(enriched[1]["worker"], "w1")
        self.assertEqual(enriched[1]["tries"], 3)

        self.assertEqual(enriched[2]["task_id"], "t-evac")
        self.assertEqual(enriched[2]["worker"], "uuid-w2")
        self.assertEqual(enriched[2]["tries"], 2)

        self.assertEqual(enriched[3]["task_id"], "t-audit-only")
        self.assertEqual(enriched[3]["worker"], "w2")
        self.assertEqual(enriched[3]["tries"], 2)

        self.assertIsNone(enriched[4]["task_id"])
        self.assertIsNone(enriched[4]["worker"])
        self.assertEqual(enriched[4]["tries"], 0)

    def test_write_masked_master_logs_masks_addresses_paths_and_secrets(self) -> None:
        secret_hex = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90"
        dash_tok = "dash_tok_secret_value_9876543210"
        with tempfile.TemporaryDirectory() as td:
            src0 = os.path.join(td, "master-0.log")
            src1 = os.path.join(td, "master-1.log")
            result_json = os.path.join(td, "results", "2027-01-02_soak-test.json")
            ticket = '{"id":"0123456789abcdef0123456789abcdef","addrs":["192.168.1.50:8088"]}'
            with open(src0, "w", encoding="utf-8") as f:
                f.write(
                    "\x1b[32mINFO\x1b[0m master listening on 127.0.0.1:18088 peer=192.168.1.42:55123\n"
                    f"ipv6=[fe80::1234]:8088 secret={secret_hex} Authorization: Bearer {dash_tok}\n"
                    f"ticket={ticket} invite=oxs1-invite:abcdefghijk1234567890.0123456789abcdef\n"
                    f"path={td}\\secret.txt unix=/Users/alice/private/key.pem task_id=11111111-2222-3333-4444-555555555555\n"
                )
            with open(src1, "w", encoding="utf-8") as f:
                f.write("INFO restarted master-1 peer=10.20.30.40:9000\n")

            written = endurance.write_masked_master_logs(
                result_json,
                [("master-0", src0), ("master-1", src1), ("master-2", os.path.join(td, "missing.log"))],
                forbidden=[td, secret_hex, dash_tok],
            )
            self.assertEqual(len(written), 2)
            self.assertTrue(written[0].endswith("2027-01-02_soak-test.master-0.log"))
            self.assertTrue(written[1].endswith("2027-01-02_soak-test.master-1.log"))
            self.assertEqual(os.path.dirname(written[0]), os.path.dirname(result_json))

            with open(written[0], encoding="utf-8") as f:
                body0 = f.read()
            with open(written[1], encoding="utf-8") as f:
                body1 = f.read()
            for leaked in (
                secret_hex,
                dash_tok,
                "192.168.1.42",
                "192.168.1.50",
                "fe80::1234",
                "10.20.30.40",
                "/Users/alice",
                "oxs1-invite:",
                "\x1b[",
            ):
                self.assertNotIn(leaked, body0)
                self.assertNotIn(leaked, body1)
            self.assertIn("127.0.0.1:18088", body0)
            self.assertIn("11111111-2222-3333-4444-555555555555", body0)
            self.assertIn("<ip>:<port>", body0)
            self.assertIn("<ip>:<port>", body1)
            self.assertIn("<p2p-ticket>", body0)
            self.assertIn("Bearer <redacted>", body0)
            # Passing the masked logs through assert_record_private must succeed with zero hits.
            endurance.assert_record_private(body0, forbidden=[td, secret_hex, dash_tok])
            endurance.assert_record_private(body1, forbidden=[td, secret_hex, dash_tok])

    def test_run_soak_keeps_master_logs_only_on_failure_and_records_probe_detail(self) -> None:
        secret_tok = "deadbeefcafebabe0123456789abcdef0123456789abcdef0123456789abcdef"

        def _run_case(should_pass: bool):
            with tempfile.TemporaryDirectory() as td:
                result_target = os.path.join(td, "out", "soak-case.json")
                work_root = os.path.join(td, "work")
                os.makedirs(work_root, exist_ok=True)
                probe_counter = {"n": 0}

                class FakeSoakCluster:
                    def __init__(self, _bin, workdir, **_kw):
                        self.workdir = workdir
                        os.makedirs(workdir, exist_ok=True)
                        self._master_restarting = threading.Event()
                        self._master_gen = 1
                        self._api_snapshots_taken = 1
                        self._api_snapshot_errors = []
                        self._master_task_stats = {
                            "tid-probe-1": {
                                "retry_count": 1,
                                "failover_count": 1,
                                "evacuation_count": 0,
                                "assigned_worker_id": "w-uuid-1",
                            }
                        }
                        self.compactions = [{"before_bytes": 4096, "after_bytes": 1024}]
                        self.forbidden_secrets = [secret_tok]
                        self.dashboard_addr = "127.0.0.1:18080"
                        with open(os.path.join(workdir, "master-0.log"), "w", encoding="utf-8") as mf:
                            mf.write(f"INFO master started peer=192.168.77.88:9999 secret={secret_tok}\n")

                    def start(self):
                        return self

                    def mark_soak_started(self, _t0):
                        pass

                    def active_pids(self):
                        return {"master": os.getpid()}

                    def dir_map(self):
                        return {}

                    def enter_submit(self, timeout=60.0):
                        pass

                    def exit_submit(self):
                        pass

                    def run_client(self, cli_args, timeout=120.0):
                        if cli_args and cli_args[0] == "status":
                            return subprocess.CompletedProcess(
                                cli_args, 0, '{"pending_tasks": 0, "running_tasks": 0}', ""
                            )
                        probe_counter["n"] += 1
                        tid = "tid-probe-%d" % probe_counter["n"]
                        payload = json.dumps(
                            {
                                "task_id": tid,
                                "worker_name": "jl2-win-2",
                                "worker_id": "w-uuid-1",
                                "stdout": "PROBE_OK\n",
                            }
                        )
                        return subprocess.CompletedProcess(cli_args, 0, payload, "")

                    def fetch_task_detail(self, tid):
                        if tid == "tid-probe-1":
                            return {"task_id": tid, "retry_count": 1, "assigned_worker_id": "w-uuid-1"}
                        return {"task_id": tid, "retry_count": 0, "assigned_worker_id": "w-uuid-1"}

                    def collect_remote_idle_and_samples(self):
                        return {}

                    def idle_disk_snapshot(self):
                        return {
                            "idle_blob_store_bytes": 0,
                            "idle_worker_cache_bytes": {},
                            "idle_sandbox_entries": {},
                            "tmp_leftovers": {},
                        }

                    def snapshot_master_task_retries(self):
                        return 1

                    def stop(self):
                        pass

                    def remote_worker_metadata(self):
                        return []

                    def audit_master_logs(self, expected_task_ids=None):
                        return {
                            "unique_result_tasks": len(expected_task_ids or ()),
                            "multi_result_tasks": {},
                            "queue_record_errors": 0,
                            "missing_from_master_results": [],
                            "untracked_master_results": [],
                            "requeued_task_ids": [],
                            "evacuated_task_ids": [],
                        }

                    def master_log_paths(self):
                        return [("master-0", os.path.join(self.workdir, "master-0.log"))]

                    def leftover_pids(self):
                        return []

                    def leftover_process_trees(self):
                        return []

                args = types.SimpleNamespace(
                    bin=sys.executable,
                    worker_python=sys.executable,
                    seed=1,
                    workspaces=False,
                    session_resume_hold_secs=None,
                    rate_mbps=None,
                    delay_ms=0.0,
                    keep_workdir=False,
                )
                parsed_params = {
                    "duration_s": 0.2,
                    "sample_interval_s": 0.1,
                    "probe_interval_s": 0.5,
                    "fault_scale": 1.0,
                    "load_scale": 0.1,
                    "workers": 2,
                    "slots": 2,
                    "max_queue_size": 64,
                    "blob_store_mb": 256,
                    "blob_cache_mb": 128,
                    "master_only": False,
                }
                fake_eval = {
                    "all_passed": should_pass,
                    "checks": {"4_probe_p99": {"passed": should_pass}},
                }
                with (
                    mock.patch.object(endurance, "SoakCluster", FakeSoakCluster),
                    mock.patch.object(endurance, "plan_soak_minute", return_value=[]),
                    mock.patch.object(endurance, "plan_soak_faults", return_value=[]),
                    mock.patch.object(endurance, "evaluate_soak_pass_checks", return_value=fake_eval),
                    mock.patch.object(endurance.time, "sleep", return_value=None),
                ):
                    res = endurance.run_soak(
                        args,
                        work_root,
                        parsed_params,
                        failure_log_base_path=result_target,
                    )

                out_dir = os.path.dirname(result_target)
                kept_path = os.path.join(out_dir, "soak-case.master-0.log")
                if should_pass:
                    self.assertNotIn("kept_master_logs", res)
                    self.assertFalse(os.path.exists(kept_path))
                else:
                    self.assertEqual(res.get("kept_master_logs"), ["soak-case.master-0.log"])
                    self.assertTrue(os.path.isfile(kept_path))
                    with open(kept_path, encoding="utf-8") as f:
                        log_text = f.read()
                    self.assertNotIn("192.168.77.88", log_text)
                    self.assertNotIn(secret_tok, log_text)
                    self.assertIn("<ip>:<port>", log_text)
                    self.assertIn("<redacted>", log_text)
                    endurance.assert_record_private(log_text, forbidden=[work_root, secret_tok])

                samples = res["probe_summary"]["samples"]
                self.assertGreaterEqual(len(samples), 1)
                first = samples[0]
                self.assertEqual(first["task_id"], "tid-probe-1")
                self.assertEqual(first["worker"], "jl2-win-2")
                self.assertEqual(first["tries"], 2)

        _run_case(should_pass=True)
        _run_case(should_pass=False)

    def test_masking_and_privacy_scanner_cover_ipv6_hostnames_mdns_paths_and_auth_tokens(self) -> None:
        raw_samples = [
            "peer=[fe80::1234:5678%en0]:55123 link=[fe80::1234:5678%12]:55123",
            "bare=fe80::1234:5678 alt=2001:db8::1 ula=fd00::1",
            "worker=worker-DESKTOP-3EPV830 slot=DESKTOP-3EPV830_0",
            "mdns=Duongs-MacBook-Pro.local:8088 other=DESKTOP-IT8UKCD.local",
            "win=E:/ox-tmp/foo.txt home=C:/Users/Admin/work/file.bin",
            "http://127.0.0.1:8080/api/status?token=superSecretQueryTok99&foo=1&token=secondTok88",
            "X-API-Key: mySecretApiKey12345 Authorization: Bearer myBearerTok98765",
            "invite=OXS1-INVITE:AbCdEfGhIjKlMnOpQrStUvWxYz",
        ]
        # 1. Raw unmasked samples MUST trigger assert_record_private before masking.
        for sample in raw_samples:
            with self.assertRaises(ValueError, msg="raw sample should fail privacy scan: %s" % sample):
                endurance.assert_record_private(sample, forbidden=["DESKTOP-3EPV830"])

        # 2. Masked samples MUST scrub every secret/address/path/host while keeping loopback, timestamps, and http:// URLs intact.
        combined = "\n".join(raw_samples) + "\n2027-01-02T13:49:08Z ok [::1]:8088 ::1 http://127.0.0.1:8080/ok"
        masked = endurance.redact_text(combined, extra_secrets=["DESKTOP-3EPV830"])
        for leaked in (
            "fe80::1234:5678",
            "%en0",
            "%12",
            "2001:db8::1",
            "fd00::1",
            "DESKTOP-3EPV830",
            "Duongs-MacBook-Pro.local",
            "DESKTOP-IT8UKCD.local",
            "E:/ox-tmp/foo.txt",
            "C:/Users/Admin",
            "superSecretQueryTok99",
            "secondTok88",
            "mySecretApiKey12345",
            "myBearerTok98765",
            "OXS1-INVITE:",
        ):
            self.assertNotIn(leaked, masked)
        self.assertIn("2027-01-02T13:49:08Z", masked)
        self.assertIn("[::1]:8088", masked)
        self.assertIn(" ::1 ", masked)
        self.assertIn("http://127.0.0.1:8080/api/status?token=<redacted>&foo=1&token=<redacted>", masked)
        self.assertIn("http://127.0.0.1:8080/ok", masked)
        self.assertIn("X-API-Key: <redacted>", masked)
        self.assertIn("Bearer <redacted>", masked)
        self.assertIn("<host>:<port>", masked)
        self.assertIn("<host>", masked)
        endurance.assert_record_private(masked, forbidden=["DESKTOP-3EPV830"])

    def test_quarantined_master_log_excluded_from_kept_and_returns_exit_code_2(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            src_log = os.path.join(td, "master-0.log")
            with open(src_log, "w", encoding="utf-8") as f:
                f.write("INFO still-has-leak\n")
            target = os.path.join(td, "out", "soak-q.json")
            quarantined_paths: list = []

            # Simulate a surviving privacy hit after masking so write_masked_master_logs quarantines the file.
            fake_hit = [{"field": "master-0:1", "reason": "simulated surviving token"}]
            with mock.patch.object(endurance, "_scan_string_privacy", return_value=fake_hit):
                clean_written = endurance.write_masked_master_logs(
                    target,
                    [("master-0", src_log)],
                    forbidden=[],
                    quarantined_out=quarantined_paths,
                )

            self.assertEqual(clean_written, [])
            self.assertEqual(len(quarantined_paths), 1)
            self.assertIn(".quarantine.", os.path.basename(quarantined_paths[0]))
            self.assertTrue(os.path.isfile(quarantined_paths[0]))
            self.assertFalse(os.path.exists(os.path.join(td, "out", "soak-q.master-0.log")))

            # Verify cmd_soak returns exit code 2 whenever soak_res records quarantined_master_logs.
            fake_soak_res = {
                "passed": False,
                "actual_duration_s": 1.0,
                "fault_plan": [],
                "faults_executed": [],
                "fault_errors": [],
                "master_audit": {},
                "compactions": [],
                "pass_checks": {"4_probe_p99": {"passed": False}},
                "probe_summary": {"count": 0, "ok_count": 0, "samples": []},
                "resource_summary": {},
                "samples": [],
                "quarantined_master_logs": [os.path.basename(quarantined_paths[0])],
            }
            fake_args = types.SimpleNamespace(
                bin=sys.executable,
                worker_python=sys.executable,
                seed=1,
                duration="60s",
                fault_scale=1.0,
                load_scale=1.0,
                sample_interval=None,
                probe_interval=None,
                workers=1,
                slots=1,
                workspaces=False,
                max_queue_size=None,
                blob_store_mb=256,
                blob_cache_mb=128,
                session_resume_hold_secs=None,
                rate_mbps=None,
                delay_ms=0.0,
                rtt_ms=None,
                link="loopback",
                label="",
                work_dir=td,
                keep_workdir=False,
                out=target,
                no_write=True,
                master_only=False,
                expect_workers=None,
                control_listen=None,
                secret_file=None,
            )
            fake_parsed = {
                "duration_s": 60.0,
                "fault_scale": 1.0,
                "load_scale": 1.0,
                "sample_interval_s": 5.0,
                "probe_interval_s": 6.0,
                "workers": 1,
                "slots": 1,
                "max_queue_size": 100,
                "blob_store_mb": 256,
                "blob_cache_mb": 128,
                "master_only": False,
                "link": "loopback",
                "expect_workers": [],
            }
            fake_meta = {
                "started": datetime.datetime(2027, 1, 2, tzinfo=datetime.timezone.utc),
                "git": {},
                "version": "0.5.1",
                "hw": {},
                "os_facts": {},
                "av_realtime": False,
                "loopback_rtt_ms": 0.1,
            }
            with (
                mock.patch.object(endurance, "validate_soak_args", return_value=fake_parsed),
                mock.patch.object(endurance, "_prepare_work_root", return_value=(td, {"ok": True})),
                mock.patch.object(endurance, "_collect_env_metadata", return_value=fake_meta),
                mock.patch.object(endurance, "run_soak", return_value=fake_soak_res),
                mock.patch.object(endurance, "_save_or_print_record", return_value=False),
            ):
                rc = endurance.cmd_soak(fake_args)
            self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
