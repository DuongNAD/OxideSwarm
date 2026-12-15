#!/usr/bin/env python3
"""Tests for packaging/usb/make_kit.sh version, token, HTTPS, symlink, and SHA256SUMS guards."""

import hashlib
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "packaging" / "usb" / "make_kit.sh"

TARGETS = (
    "aarch64-apple-darwin.tar.gz",
    "x86_64-apple-darwin.tar.gz",
    "x86_64-pc-windows-msvc.zip",
    "x86_64-unknown-linux-gnu.tar.gz",
)
VALID_TOKEN = "oxs1-join:test-payload-0123456789abcdef"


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


def build_fake_archives(archives_dir, version="9.9.9", *, crlf=False, uppercase=False, binary_star=False, duplicate_conflict=False):
    archives_dir.mkdir(parents=True, exist_ok=True)
    lines = []
    for t in TARGETS:
        name = f"oxideswarm-{version}-{t}"
        payload = f"fake-archive-{name}\n".encode("ascii")
        (archives_dir / name).write_bytes(payload)
        digest = hashlib.sha256(payload).hexdigest()
        if uppercase:
            digest = digest.upper()
        prefix = "*" if binary_star else " "
        lines.append(f"{digest} {prefix}{name}")
        if duplicate_conflict:
            lines.append(f"{'0' * 64}  {name}")
    sep = "\r\n" if crlf else "\n"
    (archives_dir / "SHA256SUMS").write_bytes((sep.join(lines) + sep).encode("ascii"))


class TestUsbMakeKitShGuards(unittest.TestCase):
    def test_static_contract_lf_https_and_guards(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertNotIn(b"\r", raw, "packaging/usb/make_kit.sh must use LF line endings")
        text = raw.decode("utf-8")
        self.assertIn("--proto '=https' --tlsv1.2", text)
        self.assertNotIn("curl -fsSL ", text, "every curl call must enforce --proto '=https' --tlsv1.2")
        self.assertIn("https://?*", text)
        self.assertIn("validate_version()", text)

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_rejects_invalid_version_and_malformed_or_oversized_tokens(self):
        with tempfile.TemporaryDirectory(prefix="ox-mkkit-ver-") as tmp:
            tmp_p = pathlib.Path(tmp)
            stick = tmp_p / "stick"
            stick.mkdir()
            archives = tmp_p / "archives"
            build_fake_archives(archives, "9.9.9")
            script_bash = to_bash_path(str(SCRIPT_PATH))

            for bad_ver in ("../evil", '9.9.9","evil":true', "9.9.9/foo", "9.9.9?x=1", ""):
                r = subprocess.run(
                    [
                        BASH,
                        script_bash,
                        to_bash_path(str(stick)),
                        "--version",
                        bad_ver,
                        "--archives",
                        to_bash_path(str(archives)),
                    ],
                    input=VALID_TOKEN + "\n",
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(r.returncode, 0, f"bad version {bad_ver!r} unexpectedly succeeded:\n{r.stdout}")
                self.assertFalse((stick / "OxideSwarm").exists(), f"bad version {bad_ver!r} created kit dir")

            # Empty payload after oxs1-join: and oversized >8192B token must be refused.
            for bad_tok in ("oxs1-join:\n", "oxs1-join:" + ("A" * 9000) + "\n"):
                r = subprocess.run(
                    [
                        BASH,
                        script_bash,
                        to_bash_path(str(stick)),
                        "--version",
                        "9.9.9",
                        "--archives",
                        to_bash_path(str(archives)),
                    ],
                    input=bad_tok,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(r.returncode, 0, f"bad token len={len(bad_tok)} unexpectedly succeeded:\n{r.stdout}")
                self.assertFalse((stick / "OxideSwarm").exists())

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_sha256sums_crlf_uppercase_star_and_duplicate_conflict(self):
        with tempfile.TemporaryDirectory(prefix="ox-mkkit-sums-") as tmp:
            tmp_p = pathlib.Path(tmp)
            stick = tmp_p / "stick"
            stick.mkdir()
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # CRLF + uppercase hex + binary '*' prefix must succeed cleanly.
            arch_win = tmp_p / "arch_win"
            build_fake_archives(arch_win, "9.9.9", crlf=True, uppercase=True, binary_star=True)
            r_ok = subprocess.run(
                [
                    BASH,
                    script_bash,
                    to_bash_path(str(stick)),
                    "--version",
                    "9.9.9",
                    "--archives",
                    to_bash_path(str(arch_win)),
                ],
                input=VALID_TOKEN + "\n",
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_ok.returncode, 0, f"CRLF/uppercase/* SHA256SUMS failed:\n{r_ok.stdout}")
            self.assertTrue((stick / "OxideSwarm" / "join.token").is_file())

            # Conflicting duplicate entries in SHA256SUMS must fail closed.
            arch_dup = tmp_p / "arch_dup"
            build_fake_archives(arch_dup, "9.9.9", duplicate_conflict=True)
            stick2 = tmp_p / "stick2"
            stick2.mkdir()
            r_dup = subprocess.run(
                [
                    BASH,
                    script_bash,
                    to_bash_path(str(stick2)),
                    "--version",
                    "9.9.9",
                    "--archives",
                    to_bash_path(str(arch_dup)),
                ],
                input=VALID_TOKEN + "\n",
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(r_dup.returncode, 0, f"conflicting duplicate SHA256SUMS succeeded:\n{r_dup.stdout}")

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_replace_preserves_existing_kit_on_bad_archives_and_refuses_non_https_tool_url(self):
        with tempfile.TemporaryDirectory(prefix="ox-mkkit-rep-") as tmp:
            tmp_p = pathlib.Path(tmp)
            stick = tmp_p / "stick"
            existing = stick / "OxideSwarm"
            existing.mkdir(parents=True)
            (existing / "install.sh").write_text("#!/bin/sh\n", encoding="ascii", newline="\n")
            (existing / "sentinel.txt").write_text("KEEP_EXISTING_KIT\n", encoding="ascii", newline="\n")
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # Missing --archives folder must fail BEFORE wiping existing kit under --replace.
            r_bad_arch = subprocess.run(
                [
                    BASH,
                    script_bash,
                    to_bash_path(str(stick)),
                    "--version",
                    "9.9.9",
                    "--archives",
                    to_bash_path(str(tmp_p / "does_not_exist")),
                    "--replace",
                ],
                input=VALID_TOKEN + "\n",
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(r_bad_arch.returncode, 0, r_bad_arch.stdout)
            self.assertTrue(
                (existing / "sentinel.txt").is_file(),
                "--replace wiped existing kit before validating --archives!",
            )

            # Non-HTTPS URL in tools.lock must be refused.
            archives = tmp_p / "archives"
            build_fake_archives(archives, "9.9.9")
            tools_dir = tmp_p / "tools_dir"
            tools_dir.mkdir()
            tool_payload = b"fake-python-zip"
            (tools_dir / "python.zip").write_bytes(tool_payload)
            digest = hashlib.sha256(tool_payload).hexdigest()
            bad_lock = tmp_p / "bad_tools.lock"
            bad_lock.write_text(
                f"python\tpython\t3.15.2\tpython.zip\t{digest}\thttp://insecure.example/python.zip\n",
                encoding="ascii",
                newline="\n",
            )
            stick3 = tmp_p / "stick3"
            stick3.mkdir()
            r_http = subprocess.run(
                [
                    BASH,
                    script_bash,
                    to_bash_path(str(stick3)),
                    "--version",
                    "9.9.9",
                    "--archives",
                    to_bash_path(str(archives)),
                    "--toolset",
                    "python",
                    "--tools-dir",
                    to_bash_path(str(tools_dir)),
                    "--tools-lock",
                    to_bash_path(str(bad_lock)),
                ],
                input=VALID_TOKEN + "\n",
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(r_http.returncode, 0, f"non-HTTPS tools.lock URL succeeded:\n{r_http.stdout}")
            self.assertIn("https://", r_http.stdout.lower())

            # Unix broken symlink at $DEST/OxideSwarm must be refused explicitly.
            if os.name != "nt":
                stick_sym = tmp_p / "stick_sym"
                stick_sym.mkdir()
                os.symlink(tmp_p / "nonexistent_target", stick_sym / "OxideSwarm")
                r_sym = subprocess.run(
                    [
                        BASH,
                        script_bash,
                        to_bash_path(str(stick_sym)),
                        "--version",
                        "9.9.9",
                        "--archives",
                        to_bash_path(str(archives)),
                        "--replace",
                    ],
                    input=VALID_TOKEN + "\n",
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(r_sym.returncode, 0, r_sym.stdout)
                self.assertIn("symbolic link", r_sym.stdout.lower())


if __name__ == "__main__":
    unittest.main(verbosity=2)
