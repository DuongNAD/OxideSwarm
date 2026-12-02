"""Tests for ECO-5 Homebrew formula, OCI container definitions, and checksum updater."""

from __future__ import annotations

import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FORMULA = ROOT / "packaging" / "homebrew" / "Formula" / "oxideswarm.rb"
HOMEBREW_README = ROOT / "packaging" / "homebrew" / "README.md"
DOCKERFILE = ROOT / "packaging" / "container" / "Dockerfile"
ENTRYPOINT = ROOT / "packaging" / "container" / "entrypoint.sh"
COMPOSE = ROOT / "packaging" / "container" / "docker-compose.yml"
CONTAINER_README = ROOT / "packaging" / "container" / "README.md"
UPDATER = ROOT / "scripts" / "update_packaging_checksums.py"

sys.path.insert(0, str(ROOT / "scripts"))
import update_packaging_checksums as updater  # noqa: E402


class Eco5HomebrewTests(unittest.TestCase):
    def test_formula_structure_urls_checksums_and_no_baked_secrets(self):
        data = FORMULA.read_bytes()
        self.assertNotIn(b"\r", data, "Formula must use LF line endings")
        text = data.decode("utf-8")

        self.assertIn("class Oxideswarm < Formula", text)
        self.assertIn('license any_of: ["MIT", "Apache-2.0"]', text)
        self.assertIn('bin.install "oxideswarm", "rusty-grid", "ox-mode"', text)
        self.assertIn('doc.install "README.md", "LICENSE-MIT", "LICENSE-APACHE"', text)
        self.assertIn("on_macos do", text)
        self.assertIn("on_linux do", text)
        for arch_archive in (
            "aarch64-apple-darwin.tar.gz",
            "x86_64-apple-darwin.tar.gz",
            "x86_64-unknown-linux-gnu.tar.gz",
        ):
            self.assertIn(arch_archive, text)

        shas = re.findall(r'sha256\s+"([0-9a-f]{64})"', text)
        self.assertEqual(len(shas), 3, "Expected 3 SHA-256 checksums (macOS arm64/intel + Linux amd64)")
        self.assertEqual(len(set(shas)), 3, "Checksums for the 3 archives must be distinct")

        # No cluster secrets or tokens baked into formula
        self.assertNotIn("oxs1-", text)
        self.assertNotIn("OXIDESWARM_SECRET=", text)
        self.assertIn("No cluster secret is packaged", text)
        self.assertIn("oxideswarm secret generate", text)

    def test_ruby_syntax_when_available(self):
        ruby = shutil.which("ruby")
        if ruby is None:
            self.skipTest("ruby not installed")
        proc = subprocess.run([ruby, "-c", str(FORMULA)], capture_output=True, text=True, check=False)
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)


class Eco5ContainerTests(unittest.TestCase):
    def test_dockerfile_multistage_sha256_and_nonroot(self):
        data = DOCKERFILE.read_bytes()
        self.assertNotIn(b"\r", data, "Dockerfile must use LF line endings")
        text = data.decode("utf-8")

        for stage in (
            "FROM debian:bookworm-slim AS fetcher",
            "FROM debian:bookworm-slim AS base",
            "FROM base AS master",
            "FROM base AS worker",
        ):
            self.assertIn(stage, text)

        self.assertIn("sha256sum -c -", text)
        self.assertLess(
            text.index("sha256sum -c -"),
            text.index("tar -xzf"),
            "SHA-256 verification must happen before unpacking",
        )
        self.assertIn("USER 10001:10001", text)
        self.assertIn("-m 0700 -o 10001 -g 10001", text)
        self.assertIn("EXPOSE 8088 8080", text)
        self.assertIn('HEALTHCHECK', text)
        self.assertIn('"--isolation", "off"', text)
        self.assertNotIn("OXIDESWARM_SECRET=", text)
        self.assertNotIn("oxs1-", text)

        formula_ver = re.search(r'^\s*version\s+"([^"]+)"', FORMULA.read_text(encoding="utf-8"), re.MULTILINE)
        docker_ver = re.search(r"^ARG\s+OXIDESWARM_VERSION=([^\s]+)", text, re.MULTILINE)
        self.assertIsNotNone(formula_ver)
        self.assertIsNotNone(docker_ver)
        self.assertEqual(formula_ver.group(1), docker_ver.group(1))

    def test_entrypoint_lf_executable_posix_and_runtime_behavior(self):
        data = ENTRYPOINT.read_bytes()
        self.assertNotIn(b"\r", data, "entrypoint.sh must not contain CR bytes")
        text = data.decode("utf-8")
        self.assertTrue(text.startswith("#!/bin/sh\n"))
        self.assertIn("OXIDESWARM_SECRET_FILE=/run/secrets/cluster.secret", text)
        self.assertIn("chmod 0700", text)

        if os.name == "posix":
            mode = ENTRYPOINT.stat().st_mode
            self.assertTrue(mode & stat.S_IXUSR, "entrypoint.sh must have executable bit set")
            sh_check = subprocess.run(["/bin/sh", "-n", str(ENTRYPOINT)], capture_output=True, text=True, check=False)
            self.assertEqual(sh_check.returncode, 0, sh_check.stderr)

            # Behavioral check on a modified copy pointing to a stub binary & temp secret
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = Path(tmp)
                log_file = tmp_path / "stub.log"
                stub = tmp_path / "oxideswarm"
                stub.write_text(
                    "#!/bin/sh\n"
                    f"printf 'ARGV=%s\\nENV=%s\\n' \"$*\" \"${{OXIDESWARM_SECRET_FILE:-unset}}\" >> {str(log_file)!r}\n"
                    "printf 'ARGV=%s\\nENV=%s\\n' \"$*\" \"${OXIDESWARM_SECRET_FILE:-unset}\"\n",
                    encoding="utf-8",
                )
                stub.chmod(0o755)

                secret = tmp_path / "cluster.secret"
                secret.write_text("0" * 64 + "\n", encoding="utf-8")
                secret.chmod(0o600)

                private_dir = tmp_path / "state"
                private_dir.mkdir(mode=0o755)

                ep_copy = tmp_path / "ep.sh"
                ep_copy.write_text(
                    text.replace("/usr/local/bin/oxideswarm", str(stub))
                    .replace("/run/secrets/cluster.secret", str(secret))
                    .replace("/var/lib/oxideswarm/state", str(private_dir)),
                    encoding="utf-8",
                )
                ep_copy.chmod(0o755)

                # 1. Auto-wires secret file and repairs 0700 perms
                r1 = subprocess.run(
                    [str(ep_copy), "worker", "--help"],
                    env={"PATH": os.environ.get("PATH", "/usr/bin:/bin")},
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertIn("ARGV=worker --help", r1.stdout)
                self.assertIn(f"ENV={secret}", r1.stdout)
                self.assertEqual(stat.S_IMODE(private_dir.stat().st_mode), 0o700)

                # 2. Preserves explicit OXIDESWARM_SECRET_FILE
                r2 = subprocess.run(
                    [str(ep_copy), "status"],
                    env={
                        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                        "OXIDESWARM_SECRET_FILE": "/custom/secret",
                    },
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertIn("ENV=/custom/secret", r2.stdout)

                # 3. Healthcheck subcommand translation & stdout suppression
                log_file.write_text("", encoding="utf-8")
                r3 = subprocess.run(
                    [str(ep_copy), "healthcheck"],
                    env={"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "OXIDESWARM_PORT": "9088"},
                    capture_output=True,
                    text=True,
                    check=True,
                )
                self.assertEqual(r3.stdout, "")
                logged = log_file.read_text(encoding="utf-8")
                self.assertIn("ARGV=status --master 127.0.0.1:9088 --json", logged)
                self.assertIn(f"ENV={secret}", logged)

    def test_compose_and_readmes_never_embed_secrets(self):
        compose_text = COMPOSE.read_text(encoding="utf-8")
        self.assertIn("./cluster.secret:/run/secrets/cluster.secret:ro", compose_text)
        self.assertNotIn("OXIDESWARM_SECRET=", compose_text)
        self.assertNotIn("oxs1-", compose_text)
        self.assertIn("127.0.0.1:8088:8088", compose_text)
        self.assertIn("--web-ui-addr 0.0.0.0:8080", compose_text)
        for line in compose_text.splitlines():
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            self.assertNotIn(
                "8080:8080",
                stripped,
                "Port 8080 must stay commented out unless --web-ui-addr 0.0.0.0:8080 is enabled",
            )

        gitattrs = (ROOT / ".gitattributes").read_text(encoding="utf-8")
        self.assertRegex(gitattrs, r"(?m)^\*\.rb\s+text eol=lf\s*$")
        self.assertRegex(gitattrs, r"(?m)^packaging/container/Dockerfile\s+text eol=lf\s*$")

        for doc in (HOMEBREW_README, CONTAINER_README):
            doc_text = doc.read_text(encoding="utf-8")
            self.assertIn("cluster.secret", doc_text)
            self.assertIn("update_packaging_checksums.py", doc_text)


class Eco5ChecksumUpdaterTests(unittest.TestCase):
    SAMPLE_SUMS = "\n".join(
        [
            "11" * 32 + "  oxideswarm-0.9.9-aarch64-apple-darwin.tar.gz",
            "22" * 32 + "  oxideswarm-0.9.9-x86_64-apple-darwin.tar.gz",
            "33" * 32 + "  oxideswarm-0.9.9-x86_64-unknown-linux-gnu.tar.gz",
            "44" * 32 + "  oxideswarm-0.9.9-x86_64-unknown-linux-gnu-gpu.tar.gz",
        ]
    ) + "\n"

    def test_update_and_check_roundtrip(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            sums_file = tmp_path / "SHA256SUMS"
            formula_copy = tmp_path / "oxideswarm.rb"
            docker_copy = tmp_path / "Dockerfile"
            sums_file.write_text(self.SAMPLE_SUMS, encoding="utf-8")
            formula_copy.write_text(FORMULA.read_text(encoding="utf-8"), encoding="utf-8")
            docker_copy.write_text(DOCKERFILE.read_text(encoding="utf-8"), encoding="utf-8")

            # Initial --check against 0.9.9 fails with drift
            rc_drift = updater.run("0.9.9", sums_file, formula_copy, docker_copy, check_only=True)
            self.assertEqual(rc_drift, 1)

            # Update rewrites both cleanly and passes subsequent --check
            rc_upd = updater.run("0.9.9", sums_file, formula_copy, docker_copy, check_only=False)
            self.assertEqual(rc_upd, 0)
            rc_ok = updater.run("0.9.9", sums_file, formula_copy, docker_copy, check_only=True)
            self.assertEqual(rc_ok, 0)

            f_text = formula_copy.read_text(encoding="utf-8")
            d_text = docker_copy.read_text(encoding="utf-8")
            self.assertIn('version "0.9.9"', f_text)
            self.assertIn("11" * 32, f_text)
            self.assertIn("22" * 32, f_text)
            self.assertIn("33" * 32, f_text)
            self.assertIn("ARG OXIDESWARM_VERSION=0.9.9", d_text)
            self.assertIn("OXIDESWARM_SHA256_LINUX_AMD64=" + ("33" * 32), d_text)
            self.assertIn("OXIDESWARM_SHA256_LINUX_AMD64_GPU=" + ("44" * 32), d_text)

    def test_rejects_missing_or_malformed_checksum(self):
        with self.assertRaises(ValueError):
            updater.parse_sha256sums("deadbeef  oxideswarm-0.9.9-aarch64-apple-darwin.tar.gz\n", "0.9.9")
        with self.assertRaises(ValueError):
            updater.parse_sha256sums("11" * 32 + "  oxideswarm-0.9.9-aarch64-apple-darwin.tar.gz\n", "0.9.9")


if __name__ == "__main__":
    unittest.main()
