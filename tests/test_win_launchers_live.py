#!/usr/bin/env python3
"""Real Windows execution tests for previously grep-only / untested .cmd and .ps1 launchers (R9).

Every test here runs under isolated temporary HOME / OXIDESWARM_HOME / TEMP directories with zero
network access, zero Administrator elevation, and zero side effects on the host profile.
"""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
IS_WINDOWS = os.name == "nt"
HAS_POWERSHELL = IS_WINDOWS and shutil.which("powershell") is not None


def _clean_win_env(tmp_dir: pathlib.Path, extra=None):
    env = {
        k: v
        for k, v in os.environ.items()
        if k.upper()
        not in (
            "PSMODULEPATH",
            "OXIDESWARM_HOME",
            "OXIDESWARM_BIN",
            "OXIDESWARM_SECRET",
            "OXIDESWARM_SECRET_FILE",
            "OX_EXTRA_ARGS",
            "OXIDE_MESH_NO_SHELL",
            "OXIDE_MESH_TOKEN",
        )
    }
    home = tmp_dir / "home"
    home.mkdir(exist_ok=True)
    temp = tmp_dir / "tmp"
    temp.mkdir(exist_ok=True)
    env["USERPROFILE"] = str(home)
    env["HOME"] = str(home)
    env["TEMP"] = str(temp)
    env["TMP"] = str(temp)
    if extra:
        env.update(extra)
    return env


@unittest.skipUnless(IS_WINDOWS, "Windows cmd.exe launcher runtime tests")
class TestWindowsCmdLaunchersLive(unittest.TestCase):
    def _run_cmd(self, script_rel: str, args=(), env=None, stdin_text="\r\n", timeout=30):
        script = ROOT / script_rel
        self.assertTrue(script.is_file(), f"missing launcher script: {script}")
        kwargs = dict(
            cwd=str(ROOT),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=timeout,
            check=False,
        )
        if stdin_text is None:
            kwargs["stdin"] = subprocess.DEVNULL
        else:
            kwargs["input"] = stdin_text
        return subprocess.run(
            ["cmd.exe", "/d", "/c", str(script), *args],
            **kwargs,
        )

    def test_connect_remote_cmd_help_and_fail_closed_validation(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_connect_") as tmp:
            tmp_p = pathlib.Path(tmp)
            env = _clean_win_env(tmp_p)

            # 1. --help exits 0 with documented flags.
            r_help = self._run_cmd("connect_remote.cmd", ["--help"], env=env, stdin_text="")
            self.assertEqual(r_help.returncode, 0, r_help.stdout)
            self.assertIn("--ticket-file", r_help.stdout)
            self.assertIn("--secret-file", r_help.stdout)

            # 2. Missing --ticket-file fails closed with exit 1.
            missing = tmp_p / "does_not_exist.json"
            r_miss = self._run_cmd("connect_remote.cmd", ["--ticket-file", str(missing)], env=env)
            self.assertNotEqual(r_miss.returncode, 0, r_miss.stdout)
            self.assertIn("Ticket file not found", r_miss.stdout)

            # 3. Invalid JSON ticket fails closed with exit 1.
            bad_json = tmp_p / "bad.json"
            bad_json.write_text("not-valid-json", encoding="utf-8")
            r_bad = self._run_cmd("connect_remote.cmd", ["--ticket-file", str(bad_json)], env=env)
            self.assertNotEqual(r_bad.returncode, 0, r_bad.stdout)
            self.assertIn("Invalid ticket!", r_bad.stdout)

            # 4. Ticket JSON containing a single quote is rejected (exit 4 -> ticket_quote).
            quote_json = tmp_p / "quote.json"
            quote_json.write_text('{"id":"node\'injected"}', encoding="utf-8")
            r_quote = self._run_cmd(
                "connect_remote.cmd", ["--ticket-file", str(quote_json)], env=env
            )
            self.assertNotEqual(r_quote.returncode, 0, r_quote.stdout)
            self.assertIn("single quote", r_quote.stdout)

            # 5. Valid JSON ticket with no cluster.secret in isolated USERPROFILE fails closed.
            valid_json = tmp_p / "valid.json"
            valid_json.write_text('{"id":"abc123"}', encoding="utf-8")
            r_nosec = self._run_cmd(
                "connect_remote.cmd", ["--ticket-file", str(valid_json)], env=env
            )
            self.assertNotEqual(r_nosec.returncode, 0, r_nosec.stdout)
            self.assertIn("Validated P2P Ticket format", r_nosec.stdout)
            self.assertIn("No cluster secret found", r_nosec.stdout)

    def test_agent_node_cmd_help_flags_document_no_shell(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_agent_") as tmp:
            env = _clean_win_env(pathlib.Path(tmp))
            for flag in ("--help", "-h", "/?"):
                res = self._run_cmd(
                    "packaging/agent_mesh/windows/run_agent_node.cmd",
                    [flag],
                    env=env,
                    stdin_text="",
                )
                self.assertEqual(res.returncode, 0, f"flag={flag}\n{res.stdout}")
                self.assertIn("--no-shell", res.stdout, f"flag={flag}\n{res.stdout}")

    def test_start_master_cmd_rejects_unknown_option(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_master_") as tmp:
            env = _clean_win_env(pathlib.Path(tmp))
            res = self._run_cmd(
                "windows/start_master.cmd", ["--bogus-option"], env=env, stdin_text=""
            )
            self.assertEqual(res.returncode, 1, res.stdout)
            self.assertIn("Unknown option", res.stdout)
            self.assertIn("Usage: start_master.cmd", res.stdout)

    def test_install_service_cmd_missing_args_prints_usage_without_elevation(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_svc_") as tmp:
            env = _clean_win_env(pathlib.Path(tmp))
            res = self._run_cmd("windows/install_service.cmd", [], env=env, stdin_text="")
            self.assertEqual(res.returncode, 1, res.stdout)
            self.assertIn("Usage: install_service.cmd MASTER_ADDR", res.stdout)

    def test_switch_role_cmd_unknown_command_and_status(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_role_") as tmp:
            tmp_p = pathlib.Path(tmp)
            state_dir = tmp_p / "ox_state"
            state_dir.mkdir()
            env = _clean_win_env(tmp_p, {"OXIDESWARM_HOME": str(state_dir)})

            r_bad = self._run_cmd("windows/switch_role.cmd", ["bogus"], env=env, stdin_text="")
            self.assertEqual(r_bad.returncode, 1, r_bad.stdout)
            self.assertIn("Unknown command: bogus", r_bad.stdout)

            if HAS_POWERSHELL:
                r_stat = self._run_cmd("windows/switch_role.cmd", ["status"], env=env, stdin_text="")
                self.assertEqual(r_stat.returncode, 0, r_stat.stdout)
                self.assertIn("OxideSwarm Windows Node Status", r_stat.stdout)
                self.assertIn("master : not running", r_stat.stdout)
                self.assertIn("worker : not running", r_stat.stdout)

    def test_sync_network_cmd_help_runs_python_script(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_sync_") as tmp:
            # Keep host USERPROFILE so Windows' per-user `py -3` launcher resolves Python; `--help`
            # writes nothing to the profile.
            env = {k: v for k, v in os.environ.items() if k.upper() != "PSMODULEPATH"}
            env["TEMP"] = tmp
            env["TMP"] = tmp
            res = self._run_cmd(
                "scripts/sync_network/sync_network.cmd", ["--help"], env=env, stdin_text=None
            )
            self.assertEqual(res.returncode, 0, res.stdout)
            self.assertIn("usage:", res.stdout.lower())


@unittest.skipUnless(HAS_POWERSHELL, "Windows PowerShell runtime tests for oxctl.ps1")
class TestWindowsOxctlStatusAndStartLive(unittest.TestCase):
    def _run_oxctl(self, args, env, timeout=30):
        script = ROOT / "windows" / "oxctl.ps1"
        self.assertTrue(script.is_file(), f"missing oxctl.ps1: {script}")
        return subprocess.run(
            ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script), *args],
            cwd=str(ROOT),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=timeout,
            check=False,
        )

    def test_oxctl_status_and_fast_exit_worker_cleanup(self):
        with tempfile.TemporaryDirectory(prefix="ox_r9_oxctl_") as tmp:
            tmp_p = pathlib.Path(tmp)
            state_dir = tmp_p / "ox_state"
            state_dir.mkdir()
            env = _clean_win_env(tmp_p, {"OXIDESWARM_HOME": str(state_dir)})

            # 1. `oxctl.ps1 status` reports clean state and missing secret in isolated state dir.
            r_status = self._run_oxctl(["status"], env=env)
            self.assertEqual(r_status.returncode, 0, r_status.stdout)
            self.assertIn("master : not running", r_status.stdout)
            self.assertIn("worker : not running", r_status.stdout)
            self.assertIn("Cluster secret: missing", r_status.stdout)

            # 2. `oxctl.ps1 start worker` with a fast-exiting stub OXIDESWARM_BIN detects exit,
            #    prints log tail, removes stale worker.pid, and returns non-zero.
            stub = tmp_p / "fake_oxideswarm.cmd"
            stub.write_text(
                "@echo off\r\necho SIMULATED_MISSING_SECRET_ERR 1>&2\r\nexit /b 7\r\n",
                encoding="ascii",
            )
            env_stub = dict(env, OXIDESWARM_BIN=str(stub))
            r_start = self._run_oxctl(
                ["start", "worker", "-MasterAddr", "127.0.0.1:8088", "-WorkerName", "r9-stub"],
                env=env_stub,
            )
            self.assertEqual(r_start.returncode, 1, r_start.stdout)
            self.assertIn("exited right after starting", r_start.stdout)
            self.assertIn("SIMULATED_MISSING_SECRET_ERR", r_start.stdout)
            self.assertFalse(
                (state_dir / "run" / "worker.pid").exists(),
                "stale worker.pid must be removed after fast exit",
            )


if __name__ == "__main__":
    unittest.main(verbosity=2)
