#!/usr/bin/env python3
"""Tests for packaging/android/termux/install_termux_daemon.sh CLI, EOF, umask, and symlink guards."""

import os
import pathlib
import shutil
import stat
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "packaging" / "android" / "termux" / "install_termux_daemon.sh"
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


class TestTermuxInstallerGuards(unittest.TestCase):
    def test_static_contract_lf_umask_and_guards(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertNotIn(b"\r", raw, "install_termux_daemon.sh must use LF line endings")
        text = raw.decode("utf-8")
        self.assertIn("refuse_symlink()", text)
        self.assertIn("umask 077", text)
        self.assertIn("-h|--help", text)
        self.assertIn('mkdir -p "${PREFIX}/bin"', text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_help_unknown_flags_noninteractive_install_and_symlinks(self):
        with tempfile.TemporaryDirectory(prefix="ox-tmx-inst-") as tmp:
            tmp_p = pathlib.Path(tmp)
            git_bin_dir = str(pathlib.Path(BASH).parent)
            base_path = to_bash_path(git_bin_dir) + (":/usr/bin:/bin" if not IS_WINDOWS else "")
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # 1. --help must exit 0 cleanly without creating config or boot hook.
            h1 = tmp_p / "home_help"
            p1 = tmp_p / "prefix_help"
            h1.mkdir()
            p1.mkdir()
            env1 = {"PATH": base_path, "HOME": to_bash_path(str(h1)), "PREFIX": to_bash_path(str(p1))}
            r_help = subprocess.run(
                [BASH, script_bash, "--help"],
                env=env1,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=20,
            )
            self.assertEqual(r_help.returncode, 0, r_help.stdout)
            self.assertFalse((h1 / ".config" / "oxideswarm" / "rusty-grid.toml").exists(), "--help ran installer!")

            # 2. Unknown flag must exit non-zero without touching files.
            r_bad = subprocess.run(
                [BASH, script_bash, "--definitely-unknown"],
                env=env1,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=20,
            )
            self.assertNotEqual(r_bad.returncode, 0, f"unknown flag exited 0:\n{r_bad.stdout}")
            self.assertFalse((h1 / ".config" / "oxideswarm" / "rusty-grid.toml").exists())

            # 3. Non-interactive install (stdin=DEVNULL, no binary, fresh $PREFIX without bin/) must NOT crash on read EOF,
            #    and empty getprop must produce a valid fallback name (never 'android-termux-').
            h2 = tmp_p / "home_ni"
            p2 = tmp_p / "prefix_ni"
            fake_bin = tmp_p / "fake_bin"
            h2.mkdir()
            p2.mkdir()
            fake_bin.mkdir()
            # Stub getprop returns empty string to exercise trailing-hyphen fallback bug.
            gp = fake_bin / "getprop"
            gp.write_text("#!/bin/sh\nprintf '\\n'\nexit 0\n", encoding="ascii", newline="\n")
            os.chmod(gp, 0o755)

            env2 = {
                "PATH": to_bash_path(str(fake_bin)) + ":" + base_path,
                "HOME": to_bash_path(str(h2)),
                "PREFIX": to_bash_path(str(p2)),
            }
            r_ni = subprocess.run(
                [BASH, script_bash],
                env=env2,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_ni.returncode, 0, f"non-interactive install crashed:\n{r_ni.stdout}")
            cfg = h2 / ".config" / "oxideswarm" / "rusty-grid.toml"
            self.assertTrue(cfg.is_file())
            cfg_text = cfg.read_text(encoding="utf-8")
            self.assertIn('name = "android-termux-node"', cfg_text, cfg_text)
            self.assertNotIn('name = "android-termux-"', cfg_text)
            if not IS_WINDOWS:
                self.assertEqual(stat.S_IMODE(cfg.stat().st_mode) & 0o077, 0)

            # 4. Installing with an explicit binary into fresh $PREFIX (without $PREFIX/bin pre-created) succeeds.
            h3 = tmp_p / "home_bin"
            p3 = tmp_p / "prefix_bin"
            h3.mkdir()
            p3.mkdir()
            src_bin = tmp_p / "fake-rusty-grid"
            src_bin.write_text("#!/bin/sh\necho 'OxideSwarm help'\n", encoding="ascii", newline="\n")
            os.chmod(src_bin, 0o755)
            env3 = {"PATH": base_path, "HOME": to_bash_path(str(h3)), "PREFIX": to_bash_path(str(p3))}
            r_bin = subprocess.run(
                [BASH, script_bash, to_bash_path(str(src_bin))],
                env=env3,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_bin.returncode, 0, f"install with explicit bin failed:\n{r_bin.stdout}")
            self.assertTrue((p3 / "bin" / "rusty-grid").is_file())

            # 5. Unix symlink at CONFIG_FILE must be refused without clobbering target.
            if not IS_WINDOWS:
                h4 = tmp_p / "home_sym"
                p4 = tmp_p / "prefix_sym"
                (h4 / ".config" / "oxideswarm").mkdir(parents=True)
                p4.mkdir()
                victim = tmp_p / "victim.toml"
                victim.write_text("KEEP_VICTIM\n", encoding="ascii")
                os.symlink(victim, h4 / ".config" / "oxideswarm" / "rusty-grid.toml")
                env4 = {"PATH": base_path, "HOME": to_bash_path(str(h4)), "PREFIX": to_bash_path(str(p4))}
                r_sym = subprocess.run(
                    [BASH, script_bash],
                    env=env4,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=20,
                )
                self.assertNotEqual(r_sym.returncode, 0, r_sym.stdout)
                self.assertEqual(victim.read_text(encoding="ascii"), "KEEP_VICTIM\n")


if __name__ == "__main__":
    unittest.main(verbosity=2)
