#!/usr/bin/env python3
"""Tests for packaging/usb/uninstall.sh root/HOME/symlink refusal, PID validation, and --keep-key cleanup."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "packaging" / "usb" / "uninstall.sh"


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


class TestUsbUninstallShGuards(unittest.TestCase):
    def test_static_contract_lf_and_safety_guards(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertNotIn(b"\r", raw, "packaging/usb/uninstall.sh must use LF line endings")
        text = raw.decode("utf-8")
        self.assertIn('[ -L "$ROOT" ]', text)
        self.assertIn('[ -L "$ROOT/bin" ]', text)
        self.assertIn('case "$PID" in', text)
        self.assertIn('"$ROOT/home/".*', text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_refuses_home_root_bad_pid_and_cleans_dotfiles_with_keep_key(self):
        with tempfile.TemporaryDirectory(prefix="ox-usbunsh-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_home = tmp_p / "home_dir"
            (fake_home / "bin").mkdir(parents=True)
            (fake_home / "bin" / "oxideswarm").write_text("#!/bin/sh\n", encoding="ascii")
            (fake_home / "important.txt").write_text("KEEP_HOME\n", encoding="ascii")

            env = dict(os.environ)
            env["HOME"] = to_bash_path(str(fake_home))
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # 1. Refusing --install-root "$HOME" (even if bin/oxideswarm exists there!) must NOT delete $HOME.
            r_home = subprocess.run(
                [BASH, script_bash, "--install-root", to_bash_path(str(fake_home)), "--yes"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(r_home.returncode, 0, r_home.stdout)
            self.assertTrue((fake_home / "important.txt").is_file(), "HOME directory was damaged!")

            # 2. Refusing --install-root "/" must exit non-zero immediately.
            r_slash = subprocess.run(
                [BASH, script_bash, "--install-root", "/", "--yes"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(r_slash.returncode, 0, r_slash.stdout)

            # 3. Malicious negative/non-numeric worker.pid (-1) must NOT invoke ps/kill with -1,
            #    and --keep-key must delete dotfiles under $ROOT/home while preserving node.key.
            inst = tmp_p / "install_ok"
            (inst / "bin").mkdir(parents=True)
            (inst / "run").mkdir(parents=True)
            (inst / "home").mkdir(parents=True)
            (inst / "bin" / "oxideswarm").write_text("#!/bin/sh\n", encoding="ascii")
            (inst / "kit-install.conf").write_text("NAME=x\n", encoding="ascii")
            (inst / "run" / "worker.pid").write_text("-1\n", encoding="ascii")
            (inst / "home" / "node.key").write_text("SECRET_NODE_KEY\n", encoding="ascii")
            (inst / "home" / "cluster.secret").write_text("CLUSTER\n", encoding="ascii")
            (inst / "home" / ".hidden_state").write_text("HIDDEN\n", encoding="ascii")

            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()
            kill_log = tmp_p / "kill_calls.log"
            (fake_bin / "kill").write_text(
                f"#!/bin/sh\necho \"$*\" >> '{to_bash_path(str(kill_log))}'\n",
                encoding="ascii",
            )
            (fake_bin / "ps").write_text(
                f"#!/bin/sh\necho '{to_bash_path(str(inst))}/bin/oxideswarm worker'\n",
                encoding="ascii",
            )
            os.chmod(fake_bin / "kill", 0o755)
            os.chmod(fake_bin / "ps", 0o755)

            env_fake = dict(env)
            env_fake["PATH"] = to_bash_path(str(fake_bin)) + ":" + env_fake.get("PATH", "")

            r_keep = subprocess.run(
                [BASH, script_bash, "--install-root", to_bash_path(str(inst)) + "/", "--yes", "--keep-key"],
                env=env_fake,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_keep.returncode, 0, r_keep.stdout)
            self.assertFalse(kill_log.exists(), "kill must not be called for invalid PID '-1'")
            self.assertFalse((inst / "bin").exists())
            self.assertTrue((inst / "home" / "node.key").is_file())
            self.assertFalse((inst / "home" / "cluster.secret").exists())
            self.assertFalse((inst / "home" / ".hidden_state").exists(), "hidden file in home/ was leaked")

            # 4. Unix symlink at $ROOT must be refused without deleting target (tested natively on Unix).
            if os.name != "nt":
                real_inst = tmp_p / "real_inst"
                (real_inst / "bin").mkdir(parents=True)
                (real_inst / "bin" / "oxideswarm").write_text("#!/bin/sh\n", encoding="ascii")
                sym_inst = tmp_p / "sym_inst"
                os.symlink(real_inst, sym_inst)
                r_sym = subprocess.run(
                    [BASH, script_bash, "--install-root", str(sym_inst), "--yes"],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(r_sym.returncode, 0, r_sym.stdout)
                self.assertTrue((real_inst / "bin" / "oxideswarm").is_file())


if __name__ == "__main__":
    unittest.main(verbosity=2)
