#!/usr/bin/env python3
"""Tests for packaging/agent_mesh/{macos,ubuntu}/run_agent_node.sh and run_agent_node.ps1 guards."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
MAC_SH = ROOT / "packaging" / "agent_mesh" / "macos" / "run_agent_node.sh"
UBU_SH = ROOT / "packaging" / "agent_mesh" / "ubuntu" / "run_agent_node.sh"
WRAPPER_PS1 = ROOT / "packaging" / "agent_mesh" / "run_agent_node.ps1"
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


class TestAgentMeshLauncherGuards(unittest.TestCase):
    def test_static_contract_eol_and_guards(self):
        for sh in (MAC_SH, UBU_SH):
            raw = sh.read_bytes()
            self.assertNotIn(b"\r", raw, f"{sh} must use LF line endings")
            text = raw.decode("utf-8")
            self.assertIn("ws://*|wss://*", text)
            self.assertIn("Unknown option:", text)
            self.assertIn("[ -L ", text)

        ps_raw = WRAPPER_PS1.read_bytes()
        self.assertIn(b"\r\n", ps_raw, "run_agent_node.ps1 must use CRLF line endings")
        ps_text = ps_raw.decode("ascii")
        self.assertIn("[switch]$NoShell", ps_text)
        self.assertIn("ReparsePoint", ps_text)
        self.assertNotIn("$env:COMPUTERNAME.ToLower()", ps_text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_posix_launchers_parse_no_shell_positionally_and_reject_bad_args(self):
        with tempfile.TemporaryDirectory(prefix="ox-mesh-sh-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()
            args_log = tmp_p / "args.log"

            # Fake python3 records invocation and terminates the parent launcher loop cleanly.
            fake_py = (
                "#!/bin/sh\n"
                'printf \'%s\\n\' "$*" >> "${FAKE_ARGS_LOG:?}"\n'
                "kill -TERM $PPID 2>/dev/null || kill -KILL $PPID 2>/dev/null || true\n"
                "exit 0\n"
            )
            for name in ("python3", "python"):
                p = fake_bin / name
                p.write_text(fake_py, encoding="ascii", newline="\n")
                os.chmod(p, 0o755)

            workdir = tmp_p / "workdir"
            workdir.mkdir()
            git_bin_dir = str(pathlib.Path(BASH).parent)
            base_path = to_bash_path(str(fake_bin)) + ":" + to_bash_path(git_bin_dir) + (
                ":/usr/bin:/bin" if not IS_WINDOWS else ""
            )

            for label, sh in (("macos", MAC_SH), ("ubuntu", UBU_SH)):
                env = dict(os.environ)
                env["PATH"] = base_path
                env["FAKE_ARGS_LOG"] = to_bash_path(str(args_log))
                script_bash = to_bash_path(str(sh))

                # 1. Passing --no-shell as $1 must NOT assign HUB_URL="--no-shell".
                args_log.write_text("", encoding="ascii")
                r1 = run_cmd_capture([BASH, script_bash, "--no-shell"], env=env, cwd=str(workdir), timeout=10)
                logged1 = args_log.read_text(encoding="utf-8")
                self.assertIn("--hub ws://127.0.0.1:8088/ws", logged1, f"{label} ($1=--no-shell):\n{r1.stdout}\nLOG={logged1}")
                self.assertIn("--no-shell", logged1)
                self.assertNotIn("--hub --no-shell", logged1)

                # 2. Passing --no-shell as $2 must NOT assign NODE_ID="--no-shell".
                args_log.write_text("", encoding="ascii")
                r2 = run_cmd_capture(
                    [BASH, script_bash, "ws://127.0.0.1:8088/ws", "--no-shell"],
                    env=env,
                    cwd=str(workdir),
                    timeout=10,
                )
                logged2 = args_log.read_text(encoding="utf-8")
                self.assertNotIn("--id --no-shell", logged2, f"{label} ($2=--no-shell):\n{r2.stdout}\nLOG={logged2}")
                self.assertIn("--no-shell", logged2)

                # 3. Invalid scheme & unknown option must fail closed before launching python.
                for bad_argv in (["http://example.com/ws"], ["--unknown-flag"], ["ws://127.0.0.1:8088/ws", "node", "extra"]):
                    args_log.write_text("", encoding="ascii")
                    r_bad = run_cmd_capture([BASH, script_bash, *bad_argv], env=env, cwd=str(workdir), timeout=6)
                    self.assertNotEqual(r_bad.returncode, 0, f"{label} accepted {bad_argv}:\n{r_bad.stdout}")
                    self.assertEqual(args_log.read_text(encoding="utf-8").strip(), "", f"{label} ran agent on {bad_argv}")

                # 4. Unix symlink at ./target/release/agent-mesh must be refused.
                if not IS_WINDOWS:
                    sym_dir = tmp_p / f"sym_{label}"
                    (sym_dir / "target" / "release").mkdir(parents=True)
                    real_bin = tmp_p / f"real_bin_{label}"
                    real_bin.write_text("#!/bin/sh\nexit 0\n", encoding="ascii")
                    os.chmod(real_bin, 0o755)
                    os.symlink(real_bin, sym_dir / "target" / "release" / "agent-mesh")
                    r_sym = run_cmd_capture([BASH, script_bash, "ws://127.0.0.1:8088/ws", "n1"], env=env, cwd=str(sym_dir), timeout=6)
                    self.assertNotEqual(r_sym.returncode, 0, f"{label} followed binary symlink:\n{r_sym.stdout}")

    @unittest.skipUnless(IS_WINDOWS and shutil.which("powershell"), "requires Windows PowerShell")
    def test_windows_wrapper_handles_missing_computername_and_forwards_no_shell(self):
        with tempfile.TemporaryDirectory(prefix="ox-mesh-wrap-") as tmp:
            tmp_p = pathlib.Path(tmp)
            win_dir = tmp_p / "windows"
            win_dir.mkdir()
            wrapper_copy = tmp_p / "run_agent_node.ps1"
            shutil.copyfile(WRAPPER_PS1, wrapper_copy)

            # Stub nested runner records received args and exits cleanly with exit code 42.
            capture_file = tmp_p / "captured.txt"
            stub = win_dir / "run_agent_node.ps1"
            stub.write_text(
                "param([string]$Hub, [string]$NodeId, [string]$BinaryPath, [switch]$NoShell)\r\n"
                f"Set-Content -LiteralPath '{capture_file}' -Value \"$Hub|$NodeId|$BinaryPath|$($NoShell.IsPresent)\"\r\n"
                "exit 42\r\n",
                encoding="ascii",
            )

            env = dict(os.environ)
            env.pop("COMPUTERNAME", None)
            r = subprocess.run(
                [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(wrapper_copy),
                    "-NoShell",
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r.returncode, 42, f"wrapper failed or lost exit code:\n{r.stdout}")
            captured = capture_file.read_text(encoding="utf-8").strip()
            self.assertIn("node-windows-unknown", captured, captured)
            self.assertTrue(captured.endswith("|True"), captured)


if __name__ == "__main__":
    unittest.main(verbosity=2)
