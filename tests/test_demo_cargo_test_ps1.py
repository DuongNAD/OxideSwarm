#!/usr/bin/env python3
"""Tests for examples/demo-cargo-test/run.ps1 (DEMO-5 PowerShell twin of DEMO-2; stdlib only)."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "examples" / "demo-cargo-test" / "run.ps1"


def _find_powershell() -> str | None:
    if sys.platform == "win32":
        return shutil.which("powershell.exe") or shutil.which("powershell")
    return shutil.which("pwsh")


PS = _find_powershell()


class TestDemoCargoTestPs1(unittest.TestCase):
    def test_demo_run_ps1_static_crlf_ascii_and_flags(self) -> None:
        raw = SCRIPT.read_bytes()
        self.assertIn(b"\r\n", raw, "run.ps1 must use CRLF per .gitattributes")
        self.assertNotIn(
            b"\n",
            raw.replace(b"\r\n", b""),
            "run.ps1 must have consistent CRLF line endings",
        )
        text = raw.decode("ascii")  # enforces pure ASCII for Windows PowerShell 5.1
        for token in (
            "--master",
            "--workspace",
            "--compare",
            "--isolation",
            "--os",
            "--worker",
            "--env",
            "--bin",
            "CARGO_HOME=.cargo-home",
            "OXIDESWARM_BIN",
        ):
            self.assertIn(token, text, f"Missing expected option/env {token}")
        self.assertNotIn(
            "--require-os",
            text,
            "oxideswarm submit uses --os, not --require-os",
        )

    @unittest.skipIf(
        PS is None or sys.platform != "win32",
        "Windows PowerShell required for live PS1 test",
    )
    def test_demo_run_ps1_with_fake_oxideswarm_binary(self) -> None:
        assert PS is not None
        with tempfile.TemporaryDirectory(prefix="ox-demo5-ps1-") as td:
            tmp = Path(td)
            proj = tmp / "My_Project"
            proj.mkdir()

            # 1. --help exits 0 and documents shared DEMO-2/DEMO-5 flags (even without Cargo.toml).
            r_help = subprocess.run(
                [PS, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(SCRIPT), "--help"],
                capture_output=True,
                text=True,
                cwd=str(proj),
                timeout=20,
            )
            self.assertEqual(r_help.returncode, 0, r_help.stdout + r_help.stderr)
            self.assertIn("--compare", r_help.stdout)
            self.assertIn("--workspace", r_help.stdout)
            self.assertIn("--env", r_help.stdout)

            # 1b. Missing Cargo.toml fails with a clear message.
            r_no_cargo = subprocess.run(
                [PS, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(SCRIPT)],
                capture_output=True,
                text=True,
                cwd=str(proj),
                timeout=20,
            )
            self.assertNotEqual(r_no_cargo.returncode, 0)
            self.assertIn("Cargo.toml", r_no_cargo.stderr)

            (proj / "Cargo.toml").write_text(
                '[package]\nname = "demo"\nversion = "0.1.0"\n',
                encoding="ascii",
            )

            # 2. Unknown flag and invalid workspace name / isolation / os / env exit non-zero on stderr.
            for bad_args in (
                ["--not-a-flag"],
                ["--workspace", "UpperCase"],
                ["--isolation", "invalid"],
                ["--os", "plan9"],
                ["--env", "NO_EQUALS"],
                ["--env", "=EMPTY_KEY"],
            ):
                r_bad = subprocess.run(
                    [PS, "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(SCRIPT), *bad_args],
                    capture_output=True,
                    text=True,
                    cwd=str(proj),
                    timeout=20,
                )
                self.assertNotEqual(
                    r_bad.returncode,
                    0,
                    f"Accepted invalid args {bad_args}: {r_bad.stdout}",
                )

            # 3. End-to-end run against a fake oxideswarm.cmd binary: doctor -> workers -> cold submit -> warm submit -> 5-line summary.
            call_log = tmp / "calls.log"
            counter_file = tmp / "submit_count.txt"
            fake_py = tmp / "fake_oxideswarm.py"
            fake_py.write_text(
                "import pathlib, sys\n"
                f"log = pathlib.Path({str(call_log)!r})\n"
                f"ctr = pathlib.Path({str(counter_file)!r})\n"
                "args = sys.argv[1:]\n"
                "with log.open('a', encoding='utf-8') as f: f.write(' '.join(args) + '\\n')\n"
                "cmd = args[0] if args else ''\n"
                "if cmd == 'doctor':\n"
                "    print('Summary: 8 passed, 0 warnings, 0 failed, 1 skipped')\n"
                "elif cmd == 'workers':\n"
                "    print('[{\"name\":\"mac-worker\",\"tags\":[\"os:macos\",\"tool:cargo\",\"feat:workspaces\",\"state:connected\"]}]')\n"
                "elif cmd == 'submit':\n"
                "    if not ctr.exists():\n"
                "        ctr.write_text('1', encoding='ascii')\n"
                "        print(\"Workspace 'demo-my_project': 42 files (1.2 MiB); sent 42 of 42 blobs (1.2 MiB), 0 already on the master\", file=sys.stderr)\n"
                "        print('Task 11111111-1111-1111-1111-111111111111 completed successfully.')\n"
                "        print('Worker: mac-worker (aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa)')\n"
                "        print('Exit Code: 0')\n"
                "        print('Execution Time: 4200ms')\n"
                "        print('test result: ok. 12 passed; 0 failed')\n"
                "    else:\n"
                "        print(\"Workspace 'demo-my_project': 42 files (1.2 MiB); sent 0 of 42 blobs (0 B), 42 already on the master\", file=sys.stderr)\n"
                "        print('Task 22222222-2222-2222-2222-222222222222 completed successfully.')\n"
                "        print('Worker: mac-worker (aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa)')\n"
                "        print('Exit Code: 0')\n"
                "        print('Execution Time: 350ms')\n"
                "        print('test result: ok. 12 passed; 0 failed')\n",
                encoding="utf-8",
                newline="\n",
            )
            fake_ox = tmp / "fake_oxideswarm.cmd"
            fake_ox.write_text(
                f'@"{sys.executable}" "{fake_py}" %*\r\n',
                encoding="ascii",
                newline="",
            )

            env = os.environ.copy()
            env["OXIDESWARM_BIN"] = str(fake_ox)
            r_ok = subprocess.run(
                [
                    PS,
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(SCRIPT),
                    "--master",
                    "127.0.0.1:18088",
                    "--os",
                    "macos",
                    "--isolation",
                    "fs",
                    "--env",
                    "RUST_BACKTRACE=1",
                    "--",
                    "-p",
                    "rusty_grid_core",
                    "--lib",
                ],
                capture_output=True,
                text=True,
                cwd=str(proj),
                env=env,
                timeout=30,
            )
            self.assertEqual(r_ok.returncode, 0, r_ok.stdout + "\nSTDERR:\n" + r_ok.stderr)
            self.assertIn("Worker:", r_ok.stdout)
            self.assertIn("mac-worker", r_ok.stdout)
            self.assertIn("First run:", r_ok.stdout)
            self.assertIn("remote exec 4.20 s", r_ok.stdout)
            self.assertIn("Second run:", r_ok.stdout)
            self.assertIn("remote exec 0.35 s", r_ok.stdout)
            self.assertIn("Local baseline:", r_ok.stdout)
            self.assertIn("skipped", r_ok.stdout)
            self.assertIn("Bytes synced:", r_ok.stdout)
            self.assertIn("1.2 MiB", r_ok.stdout)
            self.assertIn("0 B", r_ok.stdout)

            logged = call_log.read_text(encoding="ascii")
            self.assertIn("doctor --master 127.0.0.1:18088", logged)
            self.assertIn("--workspace demo-my_project", logged)
            self.assertIn("--require-tool cargo", logged)
            self.assertIn("--os macos", logged)
            self.assertNotIn("--require-os", logged)
            self.assertIn("--require-isolation fs", logged)
            self.assertIn("--env CARGO_HOME=.cargo-home", logged)
            self.assertIn("--env RUST_BACKTRACE=1", logged)
            self.assertIn("-- cargo test -p rusty_grid_core --lib", logged)

            # 4. Windows --isolation fs does NOT auto-inject relative CARGO_HOME=.cargo-home (rejected by v0.4.11),
            #    and --bin overrides OXIDESWARM_BIN while explicit --env CARGO_HOME=... passes through verbatim.
            call_log.unlink()
            counter_file.unlink()
            env_no_ox = os.environ.copy()
            env_no_ox.pop("OXIDESWARM_BIN", None)
            r_win_fs = subprocess.run(
                [
                    PS,
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(SCRIPT),
                    "--bin",
                    str(fake_ox),
                    "--os",
                    "windows",
                    "--isolation",
                    "fs",
                ],
                capture_output=True,
                text=True,
                cwd=str(proj),
                env=env_no_ox,
                timeout=30,
            )
            self.assertEqual(r_win_fs.returncode, 0, r_win_fs.stdout + "\nSTDERR:\n" + r_win_fs.stderr)
            logged2 = call_log.read_text(encoding="ascii")
            self.assertIn("--os windows", logged2)
            self.assertIn("--require-isolation fs", logged2)
            self.assertNotIn("--env CARGO_HOME=.cargo-home", logged2)

            call_log.unlink()
            counter_file.unlink()
            r_override = subprocess.run(
                [
                    PS,
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(SCRIPT),
                    "--bin",
                    str(fake_ox),
                    "--os",
                    "macos",
                    "--isolation",
                    "fs",
                    "--env",
                    "CARGO_HOME=.custom-cargo",
                ],
                capture_output=True,
                text=True,
                cwd=str(proj),
                env=env_no_ox,
                timeout=30,
            )
            self.assertEqual(r_override.returncode, 0, r_override.stdout + "\nSTDERR:\n" + r_override.stderr)
            logged3 = call_log.read_text(encoding="ascii")
            self.assertIn("--env CARGO_HOME=.custom-cargo", logged3)
            self.assertNotIn("--env CARGO_HOME=.cargo-home", logged3)


if __name__ == "__main__":
    unittest.main(verbosity=2)
