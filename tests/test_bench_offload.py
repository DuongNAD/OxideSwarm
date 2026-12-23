#!/usr/bin/env python3
"""
tests/test_bench_offload.py - checks of benchmarks/grid/bench_offload.py (BENCH-4) and of the
`--build-once` verdict of bench_shard_r2_m1.py, with a fake `oxideswarm` and a fake `cargo`.

No binary of the project, no cluster, no network. Needs only git.

Run:   python3 tests/test_bench_offload.py
"""

import contextlib
import importlib.util
import io
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
GRID = os.path.join(HERE, "..", "benchmarks", "grid")


def load(name):
    spec = importlib.util.spec_from_file_location(name, os.path.join(GRID, name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def read(path):
    with open(path, "rb") as f:
        return f.read()


bench = load("bench_offload")
shard = load("bench_shard_r2_m1")

# Prints "Compiling" when the sources differ from the last build in the target folder.
FAKE_CARGO = r'''
import hashlib, os, sys
args = sys.argv[1:]
if args[:1] == ["-V"]:
    print("cargo 0.0.0-fake"); sys.exit(0)
if args[:1] == ["fetch"]:
    sys.exit(0)
if os.environ.get("FAKE_FAIL") == args[0]:
    sys.stderr.write("error: broken in " + os.getcwd() + " on " + os.path.expanduser("~") + "\n"); sys.exit(101)
digest = hashlib.sha256(open(os.path.join("crates", "core", "src", "lib.rs"), "rb").read()).hexdigest()
target = os.environ["CARGO_TARGET_DIR"]
os.makedirs(target, exist_ok=True)
mark = os.path.join(target, "mark")
if not os.path.exists(mark) or open(mark).read() != digest:
    sys.stderr.write("   Compiling fake v0.0.0\n")
    open(mark, "w").write(digest)
'''

FAKE_OXIDESWARM = r'''
import hashlib, json, os, sys
args = sys.argv[1:]
with open(os.environ["FAKE_LOG"], "a") as log:
    log.write(json.dumps({"args": args, "cwd": os.getcwd(), "home": os.environ.get("HOME"),
                          "secret_env": os.environ.get("OXIDESWARM_SECRET")}) + "\n")
if args == ["--version"]:
    print("rusty-grid 0.0.0"); sys.exit(0)
if args[0] == "workers":
    tags = ["os:windows", "arch:x86_64", "slots:20", "iso:off", "link:TCP/LAN", "tool:cargo"]
    if not os.environ.get("FAKE_NO_WORKSPACES"):
        tags.append("feat:workspaces")
    print(json.dumps([{"name": "case-pc", "cpu_cores": 20, "ram_mb": 32000, "tags": tags}])); sys.exit(0)
command = args[args.index("--") + 1:]
if "--json" in args:
    print(json.dumps({"stdout": command[0] + " 0.0.0-fake\n"})); sys.exit(0)
if command[:2] == ["cargo", "fetch"]:
    sys.exit(0)
workspace = args[args.index("--workspace") + 1]
mark = os.path.join(os.environ["FAKE_STATE"], workspace)
digest = hashlib.sha256(open(os.path.join("crates", "core", "src", "lib.rs"), "rb").read()).hexdigest()
if not os.path.exists(mark) or open(mark).read() != digest:
    sys.stderr.write("   Compiling fake v0.0.0\n")
    open(mark, "w").write(digest)
sys.stderr.write("Workspace '%s': 3 files (1 KiB); sent 1 of 3 blobs (1 B), 2 already on the master\n" % workspace)
print("Exit Code: 0\nExecution Time: 5ms")
'''


def wrapper(directory, name, source):
    script = os.path.join(directory, name + "_fake.py")
    with open(script, "w") as f:
        f.write(source)
    if os.name == "nt":
        path = os.path.join(directory, name + ".cmd")
        with open(path, "w") as f:
            f.write('@"%s" "%s" %%*\n' % (sys.executable, script))
    else:
        path = os.path.join(directory, name)
        with open(path, "w") as f:
            f.write('#!/bin/sh\nexec "%s" "%s" "$@"\n' % (sys.executable, script))
        os.chmod(path, 0o755)
    return path


def git(repo, *args):
    subprocess.run(["git", "-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                    "-c", "core.autocrlf=false"] + list(args), check=True, capture_output=True)


class Harness(unittest.TestCase):
    ORIGINAL = b"pub fn one() -> u8 { 1 }\n"

    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.repo = os.path.join(self.tmp, "repo")
        os.makedirs(os.path.join(self.repo, "crates", "core", "src"))
        self.lib = os.path.join(self.repo, "crates", "core", "src", "lib.rs")
        with open(self.lib, "wb") as f:
            f.write(self.ORIGINAL)
        git(self.repo, "init", "-q")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-qm", "x")
        self.cargo = wrapper(self.tmp, "cargo", FAKE_CARGO)
        self.oxideswarm = wrapper(self.tmp, "oxideswarm", FAKE_OXIDESWARM)
        self.log = os.path.join(self.tmp, "calls.log")
        self.secret = os.path.join(self.tmp, "cluster.secret")
        with open(self.secret, "w") as f:
            f.write("ab" * 32)
        state = os.path.join(self.tmp, "state")
        os.mkdir(state)
        saved = dict(os.environ)
        self.addCleanup(lambda: (os.environ.clear(), os.environ.update(saved)))
        os.environ.update(FAKE_LOG=self.log, FAKE_STATE=state, OXIDESWARM_SECRET="cd" * 32)

    def run_arm(self, argv):
        args = bench.parse_args(argv + ["--repo", self.repo, "--warmups", "0"])
        with contextlib.redirect_stdout(io.StringIO()) as out:
            record = bench.run_arm(args)
        return record, out.getvalue()

    def local(self, extra=()):
        return self.run_arm(["local", "--arm", "L-mac", "--cargo", self.cargo] + list(extra))

    def offload(self, extra=(), master="192.168.1.23:8088"):
        return self.run_arm(["offload", "--bin", self.oxideswarm, "--master", master, "--worker", "case-pc",
                             "--secret-file", self.secret] + list(extra))

    def calls(self):
        with open(self.log) as f:
            return [json.loads(line) for line in f]

    def test_local_arm_runs_cold_warm_edit_for_both_commands(self):
        record, _ = self.local(["--runs", "2"])
        self.assertEqual(record["status"], "ok", record)
        self.assertEqual([(r["command"], r["cycle"]) for r in record["runs"]],
                         [("test", 1), ("build", 1), ("test", 2), ("build", 2)])
        for run in record["runs"]:
            self.assertEqual([s["phase"] for s in run["steps"]], ["cold", "warm", "edit"])
            self.assertEqual([s["compiled_lines"] for s in run["steps"]], [1, 0, 1])
        self.assertEqual(record["summary"]["build"]["edit"]["ok"], 2)
        self.assertEqual(len(record["source"]["commit"]), 40)

    def test_the_edit_stays_in_the_copy(self):
        with open(self.lib, "ab") as f:
            f.write(b"// uncommitted work\n")
        before = read(self.lib)
        record, _ = self.offload(["--runs", "1"])
        self.assertEqual(record["status"], "ok", record)
        self.assertEqual(read(self.lib), before)
        for call in self.calls():
            if "--workspace" in call["args"]:
                self.assertNotEqual(os.path.realpath(call["cwd"]), os.path.realpath(self.repo))

    def test_edit_file_outside_the_copy_is_refused(self):
        for bad in (self.lib, os.path.join("..", "x")):
            record, _ = self.local(["--runs", "1", "--edit-file", bad])
            self.assertEqual(record["status"], "failed")
        self.assertEqual(read(self.lib), self.ORIGINAL)

    def test_a_failed_command_is_recorded_and_the_other_still_runs(self):
        os.environ["FAKE_FAIL"] = "build"
        record, _ = self.local(["--runs", "1"])
        self.assertEqual(record["status"], "failed")
        test, build = record["runs"]
        self.assertEqual([s["status"] for s in test["steps"]], ["ok", "ok", "ok"])
        self.assertEqual([s["status"] for s in build["steps"]], ["failed", "skipped", "skipped"])
        self.assertIn("error: broken", build["steps"][0]["output_tail"])
        self.assertNotIn(os.path.expanduser("~"), json.dumps(record))

    def test_offload_record_holds_no_secret_address_or_name(self):
        record, printed = self.offload(["--runs", "1"])
        self.assertEqual(record["status"], "ok", record)
        text = json.dumps(record) + printed
        for forbidden in ("ab" * 32, "cd" * 32, self.secret, "192.168.1.23", "case-pc", self.tmp,
                          os.path.expanduser("~")):
            self.assertNotIn(forbidden, text)
        if len(socket.gethostname()) >= 4:
            self.assertNotIn(socket.gethostname(), text)
        self.assertEqual(record["worker"]["cpu_cores"], 20)
        self.assertEqual(record["toolchain"]["rustc"], "rustc 0.0.0-fake")
        self.assertEqual(record["runs"][0]["steps"][0]["workspace_sync"]["blobs_sent"], 1)
        for call in self.calls():
            self.assertIsNone(call["secret_env"])
            self.assertNotIn("ab" * 32, " ".join(call["args"]))

    def test_offload_checks_the_worker_first(self):
        os.environ["FAKE_NO_WORKSPACES"] = "1"
        record, _ = self.offload(["--runs", "1"])
        self.assertEqual(record["status"], "failed")
        self.assertIn("feat:workspaces", record["failure"])
        self.assertEqual([c["args"][0] for c in self.calls() if c["args"][0] == "submit"], [])

    def test_a_missing_tool_is_a_failed_arm(self):
        record, _ = self.run_arm(["local", "--arm", "L-mac", "--cargo", os.path.join(self.tmp, "nope"),
                                  "--runs", "1"])
        self.assertEqual(record["status"], "failed")
        self.assertIn("fetch", record["failure"])

    def test_record_file_and_summary_command(self):
        out = os.path.join(self.tmp, "r.json")
        with contextlib.redirect_stdout(io.StringIO()):
            rc = bench.main(["local", "--arm", "L-mac", "--cargo", self.cargo, "--repo", self.repo,
                             "--runs", "1", "--warmups", "0", "--rehearsal", "--out", out])
        self.assertEqual(rc, 0)
        with contextlib.redirect_stdout(io.StringIO()) as printed:
            bench.main(["summary", out])
        self.assertIn("incomplete", printed.getvalue())
        self.assertIn("arm O is missing", printed.getvalue())
        self.assertIn("arm L-mac is a rehearsal", printed.getvalue())


class CpuTime(unittest.TestCase):
    def test_cpu_of_a_grandchild_is_counted(self):
        burn = "import time\nwhile time.process_time() < 0.5: pass"
        parent = "import subprocess, sys; subprocess.run([sys.executable, '-c', %r], check=True)" % burn
        result = bench.run_measured([sys.executable, "-c", parent], None, dict(os.environ), 120)
        self.assertEqual(result["rc"], 0, result["stderr"])
        self.assertGreaterEqual(result["cpu_s"], 0.45)


def arm(name, wall, cpu, cycles=3, **over):
    steps = lambda: [{"phase": p, "status": "ok", "wall_s": wall, "cpu_s": cpu} for p in bench.PHASES]
    record = {
        "benchmark": "bench-4-offload", "arm": name, "status": "ok", "rehearsal": False,
        "source": {"commit": "c"}, "parameters": {"edit_file": "f", "jobs": None},
        "runs": [{"command": c, "steps": steps()} for c in bench.COMMANDS for _ in range(cycles)],
    }
    record.update(over)
    return record


def arms(offload_wall, offload_cpu, mac_wall=10.0, mac_cpu=30.0):
    return [arm("L-mac", mac_wall, mac_cpu), arm("L-win", 5.0, 5.0), arm("O", offload_wall, offload_cpu)]


class SummaryRule(unittest.TestCase):
    def row(self, records):
        return bench.decide(records)[0]

    def test_borders(self):
        self.assertEqual(self.row(arms(7.0, 30.0)), bench.ROW_SPEED)
        self.assertEqual(self.row(arms(2.1, 30.0, mac_wall=3.0)), bench.ROW_SPEED)
        self.assertEqual(self.row(arms(7.001, 3.0)), bench.ROW_FREE)
        self.assertEqual(self.row(arms(7.001, 3.001)), bench.ROW_NEITHER)

    def test_both_commands_must_pass(self):
        records = arms(7.0, 3.0)
        for run in records[2]["runs"]:
            if run["command"] == "build":
                run["steps"][2]["wall_s"] = 7.5
        self.assertEqual(self.row(records), bench.ROW_FREE)
        for run in records[2]["runs"]:
            if run["command"] == "build":
                run["steps"][2]["cpu_s"] = 3.5
        self.assertEqual(self.row(records), bench.ROW_NEITHER)

    def test_only_the_step_after_the_edit_counts(self):
        records = arms(7.0, 30.0)
        for run in records[2]["runs"]:
            run["steps"][0]["wall_s"] = 1000.0
        self.assertEqual(self.row(records), bench.ROW_SPEED)

    def test_incomplete_gives_no_row(self):
        full = arms(1.0, 1.0)
        failed = arm("O", 1.0, 1.0, status="failed")
        skipped = arm("O", 1.0, 1.0)
        skipped["runs"][0]["steps"][2] = {"phase": "edit", "status": "skipped"}
        one_command = arm("O", 1.0, 1.0)
        one_command["runs"] = [r for r in one_command["runs"] if r["command"] == "test"]
        for records in (full[:2], full[1:], [full[0], full[2]], full + [full[2]],
                        full[:2] + [failed], full[:2] + [skipped], full[:2] + [one_command],
                        full[:2] + [arm("O", 1.0, 1.0, cycles=2)],
                        full[:2] + [arm("O", 1.0, 1.0, rehearsal=True)],
                        full[:2] + [arm("O", 1.0, 1.0, source={"commit": "other"})]):
            row, reasons, _ = bench.decide(records)
            self.assertIsNone(row, records)
            self.assertTrue(reasons)
            self.assertIn("incomplete", bench.format_summary(records))


class BuildOnceVerdict(unittest.TestCase):
    def verdict(self, together, alone=(10.0, 20.0), machines=2, failures=0, runs=3):
        return shard.m1_verdict({"worker-1": [alone[0]] * runs, "worker-2": [alone[1]] * runs},
                                [together] * runs, [machines] * runs, failures, runs)["row"]

    def test_borders_against_the_fastest_machine_alone(self):
        self.assertEqual(self.verdict(5.0), shard.M1_ROW_LEADS)
        self.assertEqual(self.verdict(5.001), shard.M1_ROW_STATES)
        self.assertEqual(self.verdict(7.0), shard.M1_ROW_STATES)
        self.assertEqual(self.verdict(7.001), shard.M1_ROW_NOT)

    def test_incomplete(self):
        for row in (self.verdict(1.0, failures=1), self.verdict(1.0, machines=1), self.verdict(1.0, runs=1)):
            self.assertEqual(row, "incomplete")
        self.assertEqual(shard.m1_verdict({"worker-1": [1, 1, 1]}, [1, 1, 1], [2, 2, 2], 0, 3)["row"],
                         "incomplete")

    def test_shard_arguments(self):
        args = shard.build_once_shard_args(6, "src", [], 60, "w")
        self.assertIn("--build-once", args)
        self.assertEqual(args[args.index("--worker") + 1], "w")
        self.assertEqual(args[args.index("--") + 1:], ["--workspace", "--lib", "--locked", "--offline"])
        args = shard.build_once_shard_args(2, "src", ["a"], 60, skip_tests=["x", "y"])
        self.assertNotIn("--worker", args)
        self.assertEqual(args[args.index("--") + 1:], ["-p", "a", "--lib", "--locked", "--offline", "--", "--skip", "x",
                                                     "--skip", "y"])


if __name__ == "__main__":
    unittest.main()
