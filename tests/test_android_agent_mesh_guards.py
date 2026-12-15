#!/usr/bin/env python3
"""Tests for packaging/agent_mesh/android/{run_agent_node_adb.sh,run_agent_node_termux.sh} guards."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
ADB_SH = ROOT / "packaging" / "agent_mesh" / "android" / "run_agent_node_adb.sh"
TERMUX_SH = ROOT / "packaging" / "agent_mesh" / "android" / "run_agent_node_termux.sh"
IS_WINDOWS = os.name == "nt"


def find_bash():
    for cand in (
        r"C:\Program Files\Git\bin\bash.exe",
        r"C:\Program Files\Git\usr\bin\bash.exe",
        shutil.which("bash"),
    ):
        if cand and os.path.isfile(cand):
            return cand
    return None


BASH = find_bash()


def to_bash_path(path_str):
    if not IS_WINDOWS:
        return path_str
    p = os.path.abspath(path_str).replace("\\", "/")
    if len(p) >= 2 and p[1] == ":":
        return f"/{p[0].lower()}{p[2:]}"
    return p


def run_cmd_capture(cmd, env, cwd=None, timeout=15):
    with tempfile.NamedTemporaryFile(mode="w+", encoding="utf-8", delete=False) as tf:
        out_path = tf.name
    try:
        with open(out_path, "wb") as out_f:
            proc = subprocess.Popen(
                cmd,
                cwd=cwd,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=out_f,
                stderr=subprocess.STDOUT,
            )
            try:
                rc = proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
                rc = -1
        text = pathlib.Path(out_path).read_text(encoding="utf-8", errors="replace")
        return subprocess.CompletedProcess(cmd, rc, text, "")
    finally:
        try:
            os.unlink(out_path)
        except OSError:
            pass


class TestAndroidAgentMeshGuards(unittest.TestCase):
    def test_static_contract_lf_and_guards(self):
        for sh in (ADB_SH, TERMUX_SH):
            raw = sh.read_bytes()
            self.assertNotIn(b"\r", raw, f"{sh} must use LF line endings")
            text = raw.decode("utf-8")
            self.assertIn("ws://*|wss://*", text)
            self.assertIn("Unknown option:", text)
            self.assertIn("--no-shell", text)
            self.assertIn("[ -L ", text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_adb_launcher_blocks_shell_injection_bad_token_and_forwards_no_shell(self):
        with tempfile.TemporaryDirectory(prefix="ox-adb-guard-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()
            adb_log = tmp_p / "adb_calls.log"
            stdin_log = tmp_p / "adb_stdin.log"

            fake_adb = (
                "#!/bin/sh\n"
                'printf \'%s\\n\' "$*" >> "${FAKE_ADB_LOG:?}"\n'
                'if [ "$1" = "devices" ]; then\n'
                '  printf "List of devices attached\\nSERIAL01\\tdevice\\n"\n'
                "  exit 0\n"
                "fi\n"
                'if [ "$1" = "shell" ]; then\n'
                '  cat >> "${FAKE_STDIN_LOG:?}" 2>/dev/null || true\n'
                "fi\n"
                "exit 0\n"
            )
            adb_p = fake_bin / "adb"
            adb_p.write_text(fake_adb, encoding="ascii", newline="\n")
            os.chmod(adb_p, 0o755)

            workdir = tmp_p / "repo"
            target_dir = workdir / "target" / "aarch64-linux-android" / "release"
            target_dir.mkdir(parents=True)
            (target_dir / "agent-mesh").write_text("#!/bin/sh\n", encoding="ascii", newline="\n")

            git_bin_dir = str(pathlib.Path(BASH).parent)
            base_path = to_bash_path(str(fake_bin)) + ":" + to_bash_path(git_bin_dir) + (
                ":/usr/bin:/bin" if not IS_WINDOWS else ""
            )
            env = dict(os.environ)
            env["PATH"] = base_path
            env["FAKE_ADB_LOG"] = to_bash_path(str(adb_log))
            env["FAKE_STDIN_LOG"] = to_bash_path(str(stdin_log))
            script_bash = to_bash_path(str(ADB_SH))

            # 1. Shell injection attempts in HUB_URL or NODE_ID must be refused before calling adb.
            for bad_argv in (
                ["ws://192.0.2.10:8088/ws", "node'; touch /data/local/tmp/pwn; #"],
                ["ws://192.0.2.10:8088/ws'; id; #", "node-ok"],
                ["http://192.0.2.10:8088/ws", "node-ok"],
                ["ws://192.0.2.10:8088/ws", "node$(id)"],
                ["--unknown-flag"],
            ):
                adb_log.write_text("", encoding="ascii")
                r = run_cmd_capture([BASH, script_bash, *bad_argv], env=env, cwd=str(workdir), timeout=10)
                self.assertNotEqual(r.returncode, 0, f"ADB launcher accepted {bad_argv}:\n{r.stdout}")
                self.assertEqual(
                    adb_log.read_text(encoding="utf-8").strip(),
                    "",
                    f"ADB launcher invoked adb on malicious argv {bad_argv}:\n{adb_log.read_text()}",
                )

            # 2. Multi-line OXIDE_MESH_TOKEN must be refused.
            env_nl = dict(env, OXIDE_MESH_TOKEN="good-tok\ninjected-cmd")
            adb_log.write_text("", encoding="ascii")
            r_nl = run_cmd_capture(
                [BASH, script_bash, "ws://192.0.2.10:8088/ws", "node-ok"],
                env=env_nl,
                cwd=str(workdir),
                timeout=10,
            )
            self.assertNotEqual(r_nl.returncode, 0, f"multi-line token accepted:\n{r_nl.stdout}")
            self.assertEqual(adb_log.read_text(encoding="utf-8").strip(), "")

            # 3. Valid invocation with --no-shell in position 2 keeps default node id and passes --no-shell & single-quoted hub.
            adb_log.write_text("", encoding="ascii")
            stdin_log.write_text("", encoding="ascii")
            env_ok = dict(env, OXIDE_MESH_TOKEN="SEC15-valid-token")
            r_ok = run_cmd_capture(
                [BASH, script_bash, "ws://192.0.2.10:8088/ws", "--no-shell"],
                env=env_ok,
                cwd=str(workdir),
                timeout=10,
            )
            self.assertEqual(r_ok.returncode, 0, r_ok.stdout)
            calls = adb_log.read_text(encoding="utf-8")
            self.assertIn("node --hub 'ws://192.0.2.10:8088/ws' --id 'node-android-adb' --platform android --no-shell", calls)
            self.assertNotIn("SEC15-valid-token", calls)
            self.assertIn("SEC15-valid-token", stdin_log.read_text(encoding="utf-8"))

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_termux_launcher_parses_no_shell_positionally_and_rejects_bad_hub(self):
        with tempfile.TemporaryDirectory(prefix="ox-tmx-mesh-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()
            args_log = tmp_p / "args.log"

            fake_py = (
                "#!/bin/sh\n"
                'if [ "$1" = "-c" ]; then exit 0; fi\n'
                'printf \'%s\\n\' "$*" >> "${FAKE_ARGS_LOG:?}"\n'
                "kill -TERM $PPID 2>/dev/null || kill -KILL $PPID 2>/dev/null || true\n"
                "exit 0\n"
            )
            py_p = fake_bin / "python"
            py_p.write_text(fake_py, encoding="ascii", newline="\n")
            os.chmod(py_p, 0o755)

            workdir = tmp_p / "workdir"
            workdir.mkdir()
            git_bin_dir = str(pathlib.Path(BASH).parent)
            env = dict(os.environ)
            env["PATH"] = to_bash_path(str(fake_bin)) + ":" + to_bash_path(git_bin_dir) + (
                ":/usr/bin:/bin" if not IS_WINDOWS else ""
            )
            env["FAKE_ARGS_LOG"] = to_bash_path(str(args_log))
            script_bash = to_bash_path(str(TERMUX_SH))

            # 1. --no-shell as $2 must keep default node-android-termux (not --id --no-shell).
            args_log.write_text("", encoding="ascii")
            r = run_cmd_capture(
                [BASH, script_bash, "ws://127.0.0.1:8088/ws", "--no-shell"],
                env=env,
                cwd=str(workdir),
                timeout=10,
            )
            logged = args_log.read_text(encoding="utf-8")
            self.assertIn("--id node-android-termux", logged, f"stdout={r.stdout}\nlog={logged}")
            self.assertIn("--no-shell", logged)
            self.assertNotIn("--id --no-shell", logged)

            # 2. --no-shell alone (missing HUB_URL) and invalid scheme must exit non-zero without launching python.
            for bad_argv in (["--no-shell"], ["http://example.com/ws"], ["--bogus"]):
                args_log.write_text("", encoding="ascii")
                r_bad = run_cmd_capture([BASH, script_bash, *bad_argv], env=env, cwd=str(workdir), timeout=6)
                self.assertNotEqual(r_bad.returncode, 0, f"termux accepted {bad_argv}:\n{r_bad.stdout}")
                self.assertEqual(args_log.read_text(encoding="utf-8").strip(), "")


if __name__ == "__main__":
    unittest.main(verbosity=2)
