#!/usr/bin/env python3
"""Tests for packaging/android/termux/start_worker.sh PID, arg, binary, and symlink guards."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "packaging" / "android" / "termux" / "start_worker.sh"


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
    if os.name != "nt":
        return path_str
    p = os.path.abspath(path_str).replace("\\", "/")
    if len(p) >= 2 and p[1] == ":":
        return f"/{p[0].lower()}{p[2:]}"
    return p


def run_bash(cmd, env, cwd=None, timeout=15):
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


class TestTermuxStartWorkerGuards(unittest.TestCase):
    def test_static_contract_lf_and_guards(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertNotIn(b"\r", raw, "start_worker.sh must use LF line endings")
        text = raw.decode("utf-8")
        self.assertIn("is_valid_pid()", text)
        self.assertIn("refuse_symlink()", text)
        self.assertIn("usage 1", text)
        self.assertNotIn('elif [ -x "./rusty-grid" ]', text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_unknown_flag_and_invalid_numeric_args_fail_closed(self):
        with tempfile.TemporaryDirectory(prefix="ox-termux-args-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_home = tmp_p / "home"
            fake_home.mkdir()
            env = dict(os.environ)
            env["HOME"] = to_bash_path(str(fake_home))
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # 1. Unknown flag must exit non-zero (not usage() -> exit 0).
            r_unk = subprocess.run(
                [BASH, script_bash, "--definitely-unknown-flag"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(r_unk.returncode, 0, f"unknown flag exited 0:\n{r_unk.stdout}")

            # 2. --help must still exit 0.
            r_help = subprocess.run(
                [BASH, script_bash, "--help"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_help.returncode, 0, r_help.stdout)

            # 3. Non-positive / non-numeric --cores and --ram-mb must exit non-zero.
            for bad_args in (
                ["--cores", "0"],
                ["--cores", "abc"],
                ["--ram-mb", "-512"],
                ["--ram-mb", "notanumber"],
                ["--master", "--daemon"],
            ):
                r_bad = subprocess.run(
                    [BASH, script_bash, *bad_args],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(
                    r_bad.returncode, 0, f"{bad_args} unexpectedly exited 0:\n{r_bad.stdout}"
                )

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_refuses_non_positive_and_malformed_pid_files_without_signalling(self):
        with tempfile.TemporaryDirectory(prefix="ox-termux-pid-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_home = tmp_p / "home"
            state_dir = fake_home / ".local" / "state" / "oxideswarm"
            state_dir.mkdir(parents=True)
            kill_log = tmp_p / "kill_calls.log"
            bash_env = tmp_p / "intercept_kill.sh"
            bash_env.write_text(
                f"kill() {{\n  printf '%s\\n' \"$*\" >> '{to_bash_path(str(kill_log))}'\n  return 0\n}}\n",
                encoding="ascii",
                newline="\n",
            )

            env = dict(os.environ)
            env["HOME"] = to_bash_path(str(fake_home))
            env["BASH_ENV"] = to_bash_path(str(bash_env))
            script_bash = to_bash_path(str(SCRIPT_PATH))

            for bad_pid in ("-1", "0", "1", "-999", "not-a-pid"):
                (state_dir / "worker.pid").write_text(bad_pid + "\n", encoding="ascii", newline="\n")
                (state_dir / "worker.child.pid").write_text("0\n", encoding="ascii", newline="\n")
                if kill_log.exists():
                    kill_log.unlink()

                # --status must NOT report ACTIVE and must NOT call kill for invalid PID.
                r_st = subprocess.run(
                    [BASH, script_bash, "--status"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(
                    r_st.returncode, 0, f"--status reported ACTIVE for bad PID {bad_pid!r}:\n{r_st.stdout}"
                )
                self.assertFalse(
                    kill_log.exists(),
                    f"--status invoked kill for bad PID {bad_pid!r}: {kill_log.read_text() if kill_log.exists() else ''}",
                )

                # Rewrite PID files (in case --status removed stale ones) and test --stop.
                (state_dir / "worker.pid").write_text(bad_pid + "\n", encoding="ascii", newline="\n")
                (state_dir / "worker.child.pid").write_text("-1\n", encoding="ascii", newline="\n")
                r_stop = subprocess.run(
                    [BASH, script_bash, "--stop"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertEqual(r_stop.returncode, 0, r_stop.stdout)
                self.assertFalse(
                    kill_log.exists(),
                    f"--stop invoked kill for bad PID {bad_pid!r}: {kill_log.read_text() if kill_log.exists() else ''}",
                )
                self.assertFalse((state_dir / "worker.pid").exists())
                self.assertFalse((state_dir / "worker.child.pid").exists())

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_locate_binary_rejects_directory_and_unix_refuses_state_symlinks(self):
        with tempfile.TemporaryDirectory(prefix="ox-termux-dir-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_home = tmp_p / "home"
            fake_home.mkdir()
            workdir = tmp_p / "cwd"
            # A directory named ./rusty-grid has +x bit set; locate_binary must NOT pick it.
            (workdir / "rusty-grid").mkdir(parents=True)
            cfg_dir = fake_home / ".config" / "oxideswarm"
            cfg_dir.mkdir(parents=True)
            (cfg_dir / "rusty-grid.toml").write_text(
                '[worker]\nmaster = "192.0.2.9:8088"\n', encoding="ascii", newline="\n"
            )

            env = dict(os.environ)
            env["HOME"] = to_bash_path(str(fake_home))
            env["PREFIX"] = to_bash_path(str(tmp_p / "empty_prefix"))
            # Minimal PATH without rusty-grid so it falls through to ./rusty-grid check.
            git_usr_bin = str(pathlib.Path(BASH).parent)
            env["PATH"] = to_bash_path(git_usr_bin) + (":/usr/bin:/bin" if os.name != "nt" else "")
            script_bash = to_bash_path(str(SCRIPT_PATH))

            r_dir = run_bash(
                [BASH, script_bash, "--foreground"],
                cwd=str(workdir),
                env=env,
                timeout=4,
            )
            self.assertNotEqual(r_dir.returncode, 0, r_dir.stdout)
            self.assertIn("Could not locate executable 'rusty-grid' binary", r_dir.stdout)
            self.assertFalse(
                (fake_home / ".local" / "state" / "oxideswarm" / "worker.pid").exists(),
                "locate_binary failure must exit immediately before writing worker.pid",
            )

            # Unix symlink refusal on PID_FILE during --stop / --status.
            if os.name != "nt":
                fake_home_sym = tmp_p / "home_sym"
                state_dir = fake_home_sym / ".local" / "state" / "oxideswarm"
                state_dir.mkdir(parents=True, exist_ok=True)
                victim = tmp_p / "victim.txt"
                victim.write_text("KEEP_ME\n", encoding="ascii")
                pid_link = state_dir / "worker.pid"
                os.symlink(victim, pid_link)

                env_sym = dict(env)
                env_sym["HOME"] = to_bash_path(str(fake_home_sym))
                r_sym = subprocess.run(
                    [BASH, script_bash, "--stop"],
                    env=env_sym,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(r_sym.returncode, 0, r_sym.stdout)
                self.assertTrue(victim.is_file())
                self.assertEqual(victim.read_text(encoding="ascii"), "KEEP_ME\n")


if __name__ == "__main__":
    unittest.main(verbosity=2)
