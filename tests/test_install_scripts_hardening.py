#!/usr/bin/env python3
"""Security hardening tests for scripts/install.ps1 and scripts/install.sh."""

import hashlib
import http.server
import io
import os
import pathlib
import platform
import shutil
import socketserver
import tarfile
import tempfile
import threading
import unittest
import zipfile
import subprocess

ROOT = pathlib.Path(__file__).resolve().parent.parent
PS1_PATH = ROOT / "scripts" / "install.ps1"
SH_PATH = ROOT / "scripts" / "install.sh"
IS_WINDOWS = os.name == "nt"


def _make_zip_bytes(entries):
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, data, ext_attr in entries:
            zi = zipfile.ZipInfo(name)
            if ext_attr is not None:
                zi.external_attr = ext_attr
            zf.writestr(zi, data)
    return buf.getvalue()


def _make_tar_gz_bytes(members):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for spec in members:
            ti = tarfile.TarInfo(name=spec["name"])
            if spec.get("symlink"):
                ti.type = tarfile.SYMTYPE
                ti.linkname = spec["symlink"]
                ti.mode = 0o777
                tf.addfile(ti)
            else:
                data = spec["data"]
                ti.size = len(data)
                ti.mode = spec.get("mode", 0o755)
                tf.addfile(ti, io.BytesIO(data))
    return buf.getvalue()


class _StaticHandler(http.server.BaseHTTPRequestHandler):
    routes = {}

    def do_GET(self):
        payload = self.routes.get(self.path)
        if payload is None:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, format, *args):
        return


def _start_http_server(routes):
    handler = type("RouteHandler", (_StaticHandler,), {"routes": dict(routes)})
    srv = socketserver.TCPServer(("127.0.0.1", 0), handler)
    srv.allow_reuse_address = True
    port = srv.server_address[1]
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv, f"http://127.0.0.1:{port}"


class TestInstallScriptsHardening(unittest.TestCase):
    def test_static_contract_eol_ascii_and_guards(self):
        sh_raw = SH_PATH.read_bytes()
        ps_raw = PS1_PATH.read_bytes()
        self.assertNotIn(b"\r", sh_raw, "scripts/install.sh must use LF line endings")
        self.assertIn(b"\r\n", ps_raw, "scripts/install.ps1 must use CRLF line endings")
        # PowerShell 5.1 safety: pure ASCII in install.ps1.
        ps_raw.decode("ascii")

        sh_text = sh_raw.decode("utf-8")
        ps_text = ps_raw.decode("ascii")

        # URL scheme policy & HTTPS protocol pinning.
        self.assertIn("--proto '=https' --tlsv1.2", sh_text)
        self.assertIn("validate_download_base()", sh_text)
        self.assertIn("Test-AllowedDownloadBase", ps_text)

        # Pre-extraction archive safety & conflicting duplicate SHA256SUMS guard.
        self.assertIn("tar -tvzf", sh_text)
        self.assertIn("conflicting", sh_text.lower())
        self.assertIn("conflicting", ps_text.lower())
        self.assertIn("0xA000", ps_text)
        self.assertIn("mktemp", sh_text)

        # Preserve ADOPT-3 static invariants (no privileged/service/.oxideswarm code).
        for path, text in ((SH_PATH, sh_text), (PS1_PATH, ps_text)):
            code = "\n".join(ln for ln in text.splitlines() if ln.strip() and not ln.lstrip().startswith("#"))
            for forbidden in ("sudo", "launchctl", "systemctl", "New-Service", "sc.exe", ".oxideswarm"):
                self.assertNotIn(forbidden, code, f"{path}: forbidden token {forbidden}")

    @unittest.skipUnless(IS_WINDOWS and shutil.which("powershell"), "requires Windows PowerShell")
    def test_install_ps1_url_policy_dup_sums_zip_symlink_and_dest_dir(self):
        with tempfile.TemporaryDirectory(prefix="ox-instps-hard-") as tmp:
            tmp_p = pathlib.Path(tmp)
            env_base = dict(os.environ)
            env_base["PROCESSOR_ARCHITECTURE"] = "AMD64"
            env_base.pop("PROCESSOR_ARCHITEW6432", None)
            # Strip gh from PATH so tests never call real gh.
            clean_path = os.pathsep.join(
                p for p in env_base.get("PATH", "").split(os.pathsep)
                if p and not any(os.path.isfile(os.path.join(p, n)) for n in ("gh.exe", "gh.cmd", "gh.bat"))
            )
            env_base["PATH"] = clean_path

            def run_ps1(extra_args, download_base):
                env = dict(env_base)
                env["OXIDESWARM_DOWNLOAD_BASE"] = download_base
                return subprocess.run(
                    ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(PS1_PATH), *extra_args],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=45,
                )

            # 1. Non-loopback HTTP, file://, ftp:// must be refused (exit 2).
            for bad_url in (
                "http://example.com/releases",
                "http://192.168.1.50:8080/releases",
                "file:///C:/Windows/Temp",
                "ftp://example.com/releases",
            ):
                r = run_ps1(["--dry-run", "--version", "9.9.9", "--dir", str(tmp_p / "d1")], bad_url)
                self.assertNotEqual(r.returncode, 0, f"bad URL {bad_url!r} succeeded:\n{r.stdout}")

            # Allowed URLs (--dry-run) must still succeed.
            for ok_url in (
                "https://github.com/DuongNAD/OxideSwarm/releases/download",
                "http://127.0.0.1:18080/releases",
                "http://localhost:18080/releases",
                "http://[::1]:18080/releases",
            ):
                r = run_ps1(["--dry-run", "--version", "9.9.9", "--dir", str(tmp_p / "d2")], ok_url)
                self.assertEqual(r.returncode, 0, f"allowed URL {ok_url!r} failed:\n{r.stdout}")

            stem = "oxideswarm-9.9.9-x86_64-pc-windows-msvc"
            archive_name = f"{stem}.zip"
            good_zip = _make_zip_bytes([
                (f"{stem}/oxideswarm.exe", b"MZ_OX", None),
                (f"{stem}/rusty-grid.exe", b"MZ_RG", None),
                (f"{stem}/ox-mode.exe", b"MZ_OM", None),
            ])
            good_sha = hashlib.sha256(good_zip).hexdigest()

            # 2. Conflicting duplicate SHA256SUMS entries must fail closed.
            dup_sums = f"{good_sha}  {archive_name}\n{'0' * 64}  {archive_name}\n".encode("utf-8")
            srv, base_url = _start_http_server({
                f"/v9.9.9/{archive_name}": good_zip,
                "/v9.9.9/SHA256SUMS": dup_sums,
            })
            try:
                dst_dup = tmp_p / "dst_dup"
                r_dup = run_ps1(["--version", "9.9.9", "--dir", str(dst_dup)], base_url)
                self.assertNotEqual(r_dup.returncode, 0, f"conflicting duplicate sums succeeded:\n{r_dup.stdout}")
                self.assertFalse((dst_dup / "oxideswarm.exe").exists())
            finally:
                srv.shutdown()
                srv.server_close()

            # 3. ZIP entry carrying Unix symlink external attributes (0o120777 << 16) must be refused.
            sym_zip = _make_zip_bytes([
                (f"{stem}/oxideswarm.exe", b"/etc/passwd", 0o120777 << 16),
                (f"{stem}/rusty-grid.exe", b"MZ_RG", None),
                (f"{stem}/ox-mode.exe", b"MZ_OM", None),
            ])
            sym_sha = hashlib.sha256(sym_zip).hexdigest()
            srv2, base_url2 = _start_http_server({
                f"/v9.9.9/{archive_name}": sym_zip,
                "/v9.9.9/SHA256SUMS": f"{sym_sha}  {archive_name}\n".encode("utf-8"),
            })
            try:
                dst_sym = tmp_p / "dst_sym"
                r_sym = run_ps1(["--version", "9.9.9", "--dir", str(dst_sym)], base_url2)
                self.assertNotEqual(r_sym.returncode, 0, f"ZIP symlink entry succeeded:\n{r_sym.stdout}")
                self.assertFalse((dst_sym / "oxideswarm.exe").exists())
            finally:
                srv2.shutdown()
                srv2.server_close()

            # 4. Existing directory at destination binary path must be refused cleanly.
            srv3, base_url3 = _start_http_server({
                f"/v9.9.9/{archive_name}": good_zip,
                "/v9.9.9/SHA256SUMS": f"{good_sha}  {archive_name}\n".encode("utf-8"),
            })
            try:
                dst_dir = tmp_p / "dst_dir"
                (dst_dir / "oxideswarm.exe").mkdir(parents=True)
                r_dir = run_ps1(["--version", "9.9.9", "--dir", str(dst_dir)], base_url3)
                self.assertNotEqual(r_dir.returncode, 0, f"overwrite of directory binary succeeded:\n{r_dir.stdout}")
                self.assertTrue((dst_dir / "oxideswarm.exe").is_dir())
            finally:
                srv3.shutdown()
                srv3.server_close()

    @unittest.skipIf(IS_WINDOWS, "install.sh targets macOS/Linux")
    def test_install_sh_url_policy_dup_sums_and_tar_symlink_refusal(self):
        sysname = platform.system()
        mach = platform.machine().lower()
        target_map = {
            ("Darwin", "arm64"): "aarch64-apple-darwin",
            ("Darwin", "aarch64"): "aarch64-apple-darwin",
            ("Darwin", "x86_64"): "x86_64-apple-darwin",
            ("Linux", "x86_64"): "x86_64-unknown-linux-gnu",
            ("Linux", "amd64"): "x86_64-unknown-linux-gnu",
        }
        target = target_map.get((sysname, mach))
        if target is None:
            self.skipTest(f"unsupported host platform {sysname}/{mach}")

        with tempfile.TemporaryDirectory(prefix="ox-instsh-hard-") as tmp:
            tmp_p = pathlib.Path(tmp)
            env_base = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(tmp_p / "home")}
            (tmp_p / "home").mkdir()

            def run_sh(extra_args, download_base):
                env = dict(env_base, OXIDESWARM_DOWNLOAD_BASE=download_base)
                return subprocess.run(
                    ["bash", str(SH_PATH), *extra_args],
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=45,
                )

            # 1. Non-loopback HTTP & file:// refused; HTTPS and loopback HTTP allowed.
            for bad_url in ("http://example.com/dl", "file:///etc", "ftp://example.com/dl"):
                r = run_sh(["--dry-run", "--version", "9.9.9", "--dir", str(tmp_p / "d1")], bad_url)
                self.assertNotEqual(r.returncode, 0, f"bad URL {bad_url!r} succeeded:\n{r.stdout}")
            for ok_url in ("https://github.com/DuongNAD/OxideSwarm/releases/download", "http://127.0.0.1:18080/dl"):
                r = run_sh(["--dry-run", "--version", "9.9.9", "--dir", str(tmp_p / "d2")], ok_url)
                self.assertEqual(r.returncode, 0, f"ok URL {ok_url!r} failed:\n{r.stdout}")

            stem = f"oxideswarm-9.9.9-{target}"
            archive_name = f"{stem}.tar.gz"
            good_tar = _make_tar_gz_bytes([
                {"name": f"{stem}/oxideswarm", "data": b"#!/bin/sh\necho ok\n"},
                {"name": f"{stem}/rusty-grid", "data": b"#!/bin/sh\necho ok\n"},
                {"name": f"{stem}/ox-mode", "data": b"#!/bin/sh\necho ok\n"},
            ])
            good_sha = hashlib.sha256(good_tar).hexdigest()

            # 2. Conflicting duplicate SHA256SUMS refused.
            srv, base_url = _start_http_server({
                f"/v9.9.9/{archive_name}": good_tar,
                "/v9.9.9/SHA256SUMS": f"{good_sha}  {archive_name}\n{'0' * 64}  {archive_name}\n".encode("utf-8"),
            })
            try:
                dst_dup = tmp_p / "dst_dup"
                r_dup = run_sh(["--version", "9.9.9", "--dir", str(dst_dup)], base_url)
                self.assertNotEqual(r_dup.returncode, 0, f"conflicting dup sums succeeded:\n{r_dup.stdout}")
            finally:
                srv.shutdown()
                srv.server_close()

            # 3. Tarball containing a symlink member must be refused BEFORE extraction.
            sym_tar = _make_tar_gz_bytes([
                {"name": f"{stem}/evil_link", "symlink": "/etc/passwd"},
                {"name": f"{stem}/oxideswarm", "data": b"#!/bin/sh\necho ok\n"},
                {"name": f"{stem}/rusty-grid", "data": b"#!/bin/sh\necho ok\n"},
                {"name": f"{stem}/ox-mode", "data": b"#!/bin/sh\necho ok\n"},
            ])
            sym_sha = hashlib.sha256(sym_tar).hexdigest()
            srv2, base_url2 = _start_http_server({
                f"/v9.9.9/{archive_name}": sym_tar,
                "/v9.9.9/SHA256SUMS": f"{sym_sha}  {archive_name}\n".encode("utf-8"),
            })
            try:
                dst_sym = tmp_p / "dst_sym"
                r_sym = run_sh(["--version", "9.9.9", "--dir", str(dst_sym)], base_url2)
                self.assertNotEqual(r_sym.returncode, 0, f"tarball with symlink succeeded:\n{r_sym.stdout}")
                self.assertFalse((dst_sym / "oxideswarm").exists())
            finally:
                srv2.shutdown()
                srv2.server_close()


if __name__ == "__main__":
    unittest.main(verbosity=2)
