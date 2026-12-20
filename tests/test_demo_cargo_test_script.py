#!/usr/bin/env python3
"""Tests for examples/demo-cargo-test/run.sh (DEMO-2, bash 3.2 compatible)."""

import os
import pathlib
import shutil
import stat
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "examples" / "demo-cargo-test" / "run.sh"
README_PATH = ROOT / "examples" / "demo-cargo-test" / "README.md"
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


class TestDemoCargoTestScript(unittest.TestCase):
    def test_static_contract_lf_readme_len_and_bash_syntax(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertNotIn(b"\r", raw, "examples/demo-cargo-test/run.sh must use LF line endings")
        readme_raw = README_PATH.read_bytes()
        if not IS_WINDOWS:
            self.assertNotIn(b"\r", readme_raw, "examples/demo-cargo-test/README.md must use LF line endings")
        readme_lines = readme_raw.decode("utf-8").splitlines()
        self.assertLessEqual(len(readme_lines), 40, f"README.md has {len(readme_lines)} lines (limit 40)")
        if BASH:
            r = subprocess.run(
                [BASH, "-n", to_bash_path(str(SCRIPT_PATH))],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=15,
            )
            self.assertEqual(r.returncode, 0, f"bash -n failed:\n{r.stdout}")

    @unittest.skipUnless(BASH is not None, "requires bash")
    def test_cli_validation_and_fake_binary_end_to_end(self):
        with tempfile.TemporaryDirectory(prefix="ox-demo2-") as tmp:
            tmp_p = pathlib.Path(tmp)
            proj = tmp_p / "My_Rust.Project"
            proj.mkdir()
            (proj / "Cargo.toml").write_text('[package]\nname = "demo"\nversion = "0.1.0"\n', encoding="ascii")

            fake_bin = tmp_p / "fake_bin"
            fake_bin.mkdir()
            log_file = tmp_p / "calls.log"
            count_file = tmp_p / "submit.count"

            fake_ox = fake_bin / "oxideswarm"
            fake_ox.write_text(
                "#!/bin/sh\n"
                "set -eu\n"
                f'printf "%s\\n" "$*" >> "{to_bash_path(str(log_file))}"\n'
                'if [ "${1:-}" = "doctor" ]; then\n'
                '  if [ "${FAKE_DOCTOR_FAIL:-0}" = "1" ]; then\n'
                '    echo "doctor failed" >&2\n'
                '    exit 1\n'
                '  fi\n'
                '  echo "Doctor: 8 passed, 0 failed"\n'
                '  exit 0\n'
                'fi\n'
                'if [ "${1:-}" = "submit" ]; then\n'
                f'  c=0; [ -f "{to_bash_path(str(count_file))}" ] && c=$(cat "{to_bash_path(str(count_file))}")\n'
                '  c=$((c + 1))\n'
                f'  printf "%s" "$c" > "{to_bash_path(str(count_file))}"\n'
                '  sleep 0.1\n  if [ "$c" -eq 1 ]; then\n'
                '    echo "Workspace \'demo-custom\': 42 files (1.20 MiB); sent 42 of 42 blobs (1.20 MiB), 0 already on the master" >&2\n'
                '    echo "Task 00000000-0000-0000-0000-000000000001 completed successfully."\n'
                '    echo "Worker: win-rig-1 (11111111-1111-1111-1111-111111111111)"\n'
                '    echo "Exit Code: 0"\n'
                '    echo "Execution Time: 4200ms"\n'
                '  else\n'
                '    echo "Workspace \'demo-custom\': 42 files (1.20 MiB); sent 0 of 42 blobs (0 B), 42 already on the master" >&2\n'
                '    echo "Task 00000000-0000-0000-0000-000000000002 completed successfully."\n'
                '    echo "Worker: win-rig-1 (11111111-1111-1111-1111-111111111111)"\n'
                '    echo "Exit Code: 0"\n'
                '    echo "Execution Time: 350ms"\n'
                '  fi\n'
                '  exit 0\n'
                'fi\n'
                'exit 2\n',
                encoding="ascii",
                newline="\n",
            )
            os.chmod(fake_ox, 0o755)

            fake_cargo = fake_bin / "cargo"
            fake_cargo.write_text(
                "#!/bin/sh\n"
                f'printf "CARGO %s\\n" "$*" >> "{to_bash_path(str(log_file))}"\n'
                'echo "test result: ok. 12 passed; 0 failed"\n',
                encoding="ascii",
                newline="\n",
            )
            os.chmod(fake_cargo, 0o755)

            env = dict(os.environ)
            env["PATH"] = str(fake_bin) + os.pathsep + env.get("PATH", "")
            env["TMPDIR"] = to_bash_path(str(tmp_p))
            script_bash = to_bash_path(str(SCRIPT_PATH))

            # 1. --help exits 0
            r_help = subprocess.run([BASH, script_bash, "--help"], cwd=str(proj), env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=15)
            self.assertEqual(r_help.returncode, 0, r_help.stdout)
            self.assertIn("OxideSwarm demo", r_help.stdout)

            # 2. Unknown flag and bad --isolation fail with exit 2
            for bad_args in (["--nope"], ["--master"], ["--isolation", "bogus"], ["--os", "plan9"], ["--workspace", "UpperBad"], ["--workspace", "trail."], ["--env", "NOEQUALS"], ["--env", "=val"], ["--env", "BAD KEY=1"]):
                r_bad = subprocess.run([BASH, script_bash, *bad_args], cwd=str(proj), env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=15)
                self.assertEqual(r_bad.returncode, 2, f"{bad_args} -> {r_bad.returncode}: {r_bad.stdout}")

            # 3. Missing Cargo.toml fails cleanly
            empty_dir = tmp_p / "no_cargo"
            empty_dir.mkdir()
            r_nocargo = subprocess.run([BASH, script_bash], cwd=str(empty_dir), env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=15)
            self.assertNotEqual(r_nocargo.returncode, 0, r_nocargo.stdout)
            self.assertIn("Cargo.toml", r_nocargo.stdout)

            # 4. Doctor failure aborts before submit
            env_fail = dict(env)
            env_fail["FAKE_DOCTOR_FAIL"] = "1"
            r_doc = subprocess.run([BASH, script_bash, "--bin", to_bash_path(str(fake_ox))], cwd=str(proj), env=env_fail, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=15)
            self.assertNotEqual(r_doc.returncode, 0, r_doc.stdout)
            self.assertFalse(count_file.exists(), "submit ran even though doctor failed!")
            log_file.unlink()

            # 5. Full happy path with --master secret ticket, --os, --isolation, --compare, and extra cargo args
            secret_ticket = "oxs-ticket-super-secret-value-do-not-print"
            r_ok = subprocess.run(
                [
                    BASH,
                    script_bash,
                    "--bin",
                    to_bash_path(str(fake_ox)),
                    "--master",
                    secret_ticket,
                    "--workspace",
                    "demo-custom",
                    "--os",
                    "windows",
                    "--isolation",
                    "fs",
                    "--compare",
                    "--",
                    "-p",
                    "rusty_grid_core",
                    "--lib",
                ],
                cwd=str(proj),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_ok.returncode, 0, f"stdout:\n{r_ok.stdout}\nstderr:\n{r_ok.stderr}")
            self.assertNotIn(secret_ticket, r_ok.stdout, "master ticket leaked to stdout!")
            self.assertNotIn(secret_ticket, r_ok.stderr, "master ticket leaked to stderr!")
            self.assertIn("--- OxideSwarm demo summary ---", r_ok.stdout)
            self.assertIn("Worker:             win-rig-1 (11111111-1111-1111-1111-111111111111)", r_ok.stdout)
            self.assertIn("First run (cold):", r_ok.stdout)
            self.assertNotIn("First run (cold):   0.00s", r_ok.stdout)
            self.assertIn("remote exec 4.20s", r_ok.stdout)
            self.assertIn("Second run (warm):", r_ok.stdout)
            self.assertIn("remote exec 0.35s", r_ok.stdout)
            self.assertIn("Local baseline:", r_ok.stdout)
            self.assertNotIn("skipped", r_ok.stdout)
            self.assertIn("Bytes synced:       42 of 42 blobs (1.20 MiB) -> 0 of 42 blobs (0 B)", r_ok.stdout)

            calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(calls), 4, f"expected doctor + 2 submits + local cargo, got:\n{calls}")
            self.assertEqual(calls[0], f"doctor --master {secret_ticket}")
            self.assertEqual(
                calls[1],
                f"submit --workspace demo-custom --require-tool cargo --wait --master {secret_ticket} --require-isolation fs --os windows -- cargo test -p rusty_grid_core --lib",
            )
            self.assertEqual(calls[2], calls[1])
            self.assertEqual(calls[3], "CARGO test -p rusty_grid_core --lib")

            # 5b. Unix targets (--os macos|linux) auto-inject CARGO_HOME=.cargo-home under --isolation fs
            log_file.unlink()
            count_file.unlink()
            r_mac = subprocess.run(
                [
                    BASH,
                    script_bash,
                    "--bin",
                    to_bash_path(str(fake_ox)),
                    "--workspace",
                    "demo-custom",
                    "--isolation",
                    "fs",
                    "--os",
                    "macos",
                ],
                cwd=str(proj),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_mac.returncode, 0, f"stdout:\n{r_mac.stdout}\nstderr:\n{r_mac.stderr}")
            mac_calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertIn("--env CARGO_HOME=.cargo-home", mac_calls[1])

            # 5c. Explicit --env CARGO_HOME=... overrides default .cargo-home under --isolation fs on Unix
            log_file.unlink()
            count_file.unlink()
            r_env = subprocess.run(
                [
                    BASH,
                    script_bash,
                    "--bin",
                    to_bash_path(str(fake_ox)),
                    "--workspace",
                    "demo-custom",
                    "--isolation",
                    "fs",
                    "--os",
                    "macos",
                    "--env",
                    "CARGO_HOME=custom-cargo",
                    "--env",
                    "RUST_BACKTRACE=1",
                ],
                cwd=str(proj),
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_env.returncode, 0, f"stdout:\n{r_env.stdout}\nstderr:\n{r_env.stderr}")
            env_calls = log_file.read_text(encoding="utf-8").splitlines()
            self.assertIn("--env CARGO_HOME=custom-cargo", env_calls[1])
            self.assertIn("--env RUST_BACKTRACE=1", env_calls[1])
            self.assertNotIn("CARGO_HOME=.cargo-home", env_calls[1])

            # 6. Unix symlink --bin is refused
            if not IS_WINDOWS:
                sym_bin = tmp_p / "sym_ox"
                os.symlink(fake_ox, sym_bin)
                r_sym = subprocess.run([BASH, script_bash, "--bin", str(sym_bin)], cwd=str(proj), env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=15)
                self.assertNotEqual(r_sym.returncode, 0, r_sym.stdout)
                self.assertIn("symlink", r_sym.stdout.lower())


if __name__ == "__main__":
    unittest.main(verbosity=2)
