#!/usr/bin/env python3
"""Security hardening tests for packaging/macos/install_mac_daemon.sh."""

import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "packaging" / "macos" / "install_mac_daemon.sh"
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


class TestMacosInstallerGuards(unittest.TestCase):
    def test_static_contract_no_eval_lf_xml_and_symlink_guards(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertNotIn(b"\r", raw, "install_mac_daemon.sh must use LF line endings")
        text = raw.decode("utf-8")
        self.assertNotIn("eval ", text, "root installer must not use eval")
        self.assertIn("xml_escape()", text)
        self.assertIn("refuse_symlink()", text)
        self.assertIn("require_value()", text)
        self.assertIn('refuse_symlink "${PLIST_PATH}"', text)
        self.assertIn('refuse_symlink "${DEST_BIN}"', text)
        self.assertIn('refuse_symlink "${WORKER_CONFIG_PATH}"', text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_xml_escaping_toml_newline_rejection_and_uid0_guard(self):
        with tempfile.TemporaryDirectory(prefix="ox-macinst-") as tmp:
            tmp_p = pathlib.Path(tmp)
            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()

            # Intercept `id` via BASH_ENV so the test runs identically on Windows Git Bash, Linux, and macOS.
            bash_env = tmp_p / "stub_id.sh"
            bash_env.write_text(
                "id() {\n"
                '  if [ "$1" = "-un" ]; then echo "svcuser"; return 0; fi\n'
                '  if [ "$1" = "-u" ]; then\n'
                '    if [ "$2" = "uid0alias" ] || [ "$2" = "root" ]; then echo "0"; return 0; fi\n'
                '    if [ "$2" = "svcuser" ]; then echo "501"; return 0; fi\n'
                "    return 1\n"
                "  fi\n"
                '  if [ "$1" = "-gn" ]; then echo "staff"; return 0; fi\n'
                "  return 1\n"
                "}\n",
                encoding="ascii",
                newline="\n",
            )

            env = dict(os.environ)
            env["HOME"] = to_bash_path(str(tmp_p / "home"))
            env["TMPDIR"] = to_bash_path(str(tmp_p))
            env["BASH_ENV"] = to_bash_path(str(bash_env))
            (tmp_p / "home").mkdir()
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # 1. XML metacharacters in --log-dir must be XML-escaped in the generated plist (valid XML!).
            r_xml = subprocess.run(
                [
                    BASH,
                    script_bash,
                    "--dry-run",
                    "--master",
                    "192.0.2.1:8088",
                    "--insecure",
                    "--yes",
                    "--user",
                    "svcuser",
                    "--log-dir",
                    "/tmp/ox&<evil>",
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_xml.returncode, 0, r_xml.stdout)
            m = re.search(r"(<\?xml[\s\S]*?</plist>)", r_xml.stdout)
            self.assertIsNotNone(m, f"plist XML not found in output:\n{r_xml.stdout}")
            plist_xml = m.group(1)
            self.assertIn("/tmp/ox&amp;&lt;evil&gt;/worker.log", plist_xml)
            self.assertNotIn("/tmp/ox&<evil>/worker.log", plist_xml)
            # Confirm generated XML parses cleanly without XML syntax error!
            ET.fromstring(plist_xml)

            # 2. Newline injection in --name or --master must fail closed before writing worker.toml.
            for bad_flag, bad_val in (
                ("--name", 'good"\ninsecure = true'),
                ("--master", '192.0.2.1:8088"\ninsecure = true'),
            ):
                args = [
                    BASH,
                    script_bash,
                    "--dry-run",
                    "--master",
                    "192.0.2.1:8088",
                    "--insecure",
                    "--yes",
                    "--user",
                    "svcuser",
                    bad_flag,
                    bad_val,
                ]
                r_nl = subprocess.run(
                    args,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=20,
                )
                self.assertNotEqual(r_nl.returncode, 0, f"newline injection via {bad_flag} succeeded:\n{r_nl.stdout}")

            # 3. Non-'root' account with UID 0 must be refused without --run-as-root.
            r_uid0 = subprocess.run(
                [
                    BASH,
                    script_bash,
                    "--dry-run",
                    "--master",
                    "192.0.2.1:8088",
                    "--insecure",
                    "--yes",
                    "--user",
                    "uid0alias",
                ],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=20,
            )
            self.assertNotEqual(r_uid0.returncode, 0, f"UID 0 alias bypassed root check:\n{r_uid0.stdout}")

            # 4. Missing option value after --master must exit non-zero cleanly with helpful message.
            r_miss = subprocess.run(
                [BASH, script_bash, "--master"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=20,
            )
            self.assertNotEqual(r_miss.returncode, 0, r_miss.stdout)
            self.assertIn("--master requires a value", r_miss.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
