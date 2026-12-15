#!/usr/bin/env python3
"""Tests for packaging/macos/{verify_mac_daemon.sh,uninstall_mac_daemon.sh} CLI and security guards."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
VERIFY_SH = ROOT / "packaging" / "macos" / "verify_mac_daemon.sh"
UNINSTALL_SH = ROOT / "packaging" / "macos" / "uninstall_mac_daemon.sh"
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


def run_cmd_capture(cmd, env, cwd=None, timeout=10):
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


class TestMacosDaemonScriptsGuards(unittest.TestCase):
    def test_static_contract_lf_and_symlink_guards(self):
        for sh in (VERIFY_SH, UNINSTALL_SH):
            raw = sh.read_bytes()
            self.assertNotIn(b"\r", raw, f"{sh} must use LF line endings")

        uninst = UNINSTALL_SH.read_text(encoding="utf-8")
        self.assertIn("refuse_symlink()", uninst)
        self.assertIn('refuse_symlink "${PLIST_PATH}"', uninst)
        self.assertIn('refuse_symlink "${LOG_DIR}"', uninst)
        self.assertIn('refuse_symlink "${WORK_DIR}"', uninst)
        self.assertIn('refuse_symlink "${CONFIG_DIR}"', uninst)

        verify = VERIFY_SH.read_text(encoding="utf-8")
        self.assertIn("[[ $# -lt 2", verify)
        self.assertIn('-L "$TARGET_PLIST"', verify)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_verify_mac_daemon_missing_plist_arg_exits_and_rejects_bad_user_and_exec(self):
        with tempfile.TemporaryDirectory(prefix="ox-macver-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()

            # Stub plutil returns configurable UserName and ProgramArguments[0] from env vars.
            fake_plutil = (
                "#!/bin/sh\n"
                'if [ "$1" = "-lint" ]; then echo "OK"; exit 0; fi\n'
                'if [ "$1" = "-type" ]; then\n'
                '  case "$2" in\n'
                '    Label|StandardOutPath|StandardErrorPath|WorkingDirectory|UserName) echo "string" ;;\n'
                '    ProgramArguments) echo "array" ;;\n'
                '    RunAtLoad|KeepAlive) echo "bool" ;;\n'
                '    ThrottleInterval) echo "integer" ;;\n'
                '    EnvironmentVariables) echo "dictionary" ;;\n'
                '    *) echo "missing" ;;\n'
                '  esac\n'
                '  exit 0\n'
                'fi\n'
                'if [ "$1" = "-extract" ]; then\n'
                '  case "$2:$3" in\n'
                '    Label:raw) echo "com.oxideswarm.worker" ;;\n'
                '    ProgramArguments:raw) echo "2" ;;\n'
                '    ProgramArguments:json) printf \'["%s","worker"]\\n\' "${FAKE_EXEC_ARG:?}" ;;\n'
                '    RunAtLoad:raw|KeepAlive:raw) echo "true" ;;\n'
                '    ThrottleInterval:raw) echo "10" ;;\n'
                '    StandardOutPath:raw) echo "/var/log/oxideswarm/worker.log" ;;\n'
                '    StandardErrorPath:raw) echo "/var/log/oxideswarm/worker.err.log" ;;\n'
                '    SoftResourceLimits.NumberOfFiles:raw|HardResourceLimits.NumberOfFiles:raw) echo "65536" ;;\n'
                '    WorkingDirectory:raw) echo "/var/lib/oxideswarm" ;;\n'
                '    UserName:raw) printf \'%s\\n\' "${FAKE_USER_VAL}" ;;\n'
                '    *) echo "" ;;\n'
                '  esac\n'
                '  exit 0\n'
                'fi\n'
                'exit 1\n'
            )
            pl = fake_bin / "plutil"
            pl.write_text(fake_plutil, encoding="ascii", newline="\n")
            os.chmod(pl, 0o755)

            # Ensure python3 is always resolvable inside minimal PATH (including Windows Git Bash).
            py3 = fake_bin / "python3"
            py3.write_text(f'#!/bin/sh\nexec "{to_bash_path(os.sys.executable)}" "$@"\n', encoding="ascii", newline="\n")
            os.chmod(py3, 0o755)

            dummy_plist = tmp_p / "test.plist"
            dummy_plist.write_text("<plist/>\n", encoding="ascii", newline="\n")

            git_bin_dir = str(pathlib.Path(BASH).parent)
            base_path = to_bash_path(str(fake_bin)) + ":" + to_bash_path(git_bin_dir) + (
                ":/usr/bin:/bin" if not IS_WINDOWS else ""
            )
            env_base = dict(os.environ)
            env_base["PATH"] = base_path
            verify_bash = to_bash_path(str(VERIFY_SH))
            plist_bash = to_bash_path(str(dummy_plist))

            # 1. Missing value after --plist must exit non-zero cleanly (NOT infinite-loop on shift 2!).
            r_miss = run_cmd_capture([BASH, verify_bash, "--plist"], env=env_base, timeout=4)
            self.assertNotEqual(r_miss.returncode, -1, "verify_mac_daemon.sh --plist infinite-looped!")
            self.assertNotEqual(r_miss.returncode, 0, r_miss.stdout)

            # 2. Empty UserName or numeric UID '0' (root) must FAIL check 10b.
            for bad_user in ("", "0", "root", "bad user"):
                env = dict(env_base, FAKE_EXEC_ARG="/usr/local/bin/rusty-grid", FAKE_USER_VAL=bad_user)
                r = run_cmd_capture([BASH, verify_bash, "--dry-run", "--plist", plist_bash], env=env, timeout=15)
                self.assertNotEqual(r.returncode, 0, f"UserName={bad_user!r} unexpectedly passed:\n{r.stdout}")

            # 3. Relative or disguised ProgramArguments[0] must FAIL check 4.
            for bad_exec in ("rusty-grid", "/tmp/evil-oxideswarm/sh", "/usr/local/bin/oxideswarm-evil"):
                env = dict(env_base, FAKE_EXEC_ARG=bad_exec, FAKE_USER_VAL="_oxideswarm")
                r = run_cmd_capture([BASH, verify_bash, "--dry-run", "--plist", plist_bash], env=env, timeout=15)
                self.assertNotEqual(r.returncode, 0, f"ProgramArguments[0]={bad_exec!r} unexpectedly passed:\n{r.stdout}")

            # 4. Valid plist values must PASS.
            env_ok = dict(env_base, FAKE_EXEC_ARG="/usr/local/bin/oxideswarm", FAKE_USER_VAL="_oxideswarm")
            r_ok = run_cmd_capture([BASH, verify_bash, "--dry-run", "--plist", plist_bash], env=env_ok, timeout=15)
            self.assertEqual(r_ok.returncode, 0, f"valid plist failed:\n{r_ok.stdout}")

            # 5. uninstall_mac_daemon.sh --dry-run succeeds and unknown flag fails closed.
            uninst_bash = to_bash_path(str(UNINSTALL_SH))
            r_u_dry = run_cmd_capture([BASH, uninst_bash, "--dry-run", "--purge"], env=env_base, timeout=10)
            self.assertEqual(r_u_dry.returncode, 0, r_u_dry.stdout)
            r_u_bad = run_cmd_capture([BASH, uninst_bash, "--bogus"], env=env_base, timeout=10)
            self.assertNotEqual(r_u_bad.returncode, 0, r_u_bad.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
