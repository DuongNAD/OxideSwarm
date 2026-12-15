"""Regression tests for packaging/usb/install.sh security and validation guards."""

from __future__ import annotations

import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import xml.etree.ElementTree as ET
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "packaging" / "usb" / "install.sh"


def _find_bash() -> str | None:
    if sys.platform == "win32":
        for cand in (
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ):
            if os.path.isfile(cand):
                return cand
        found = shutil.which("bash")
        if found and "system32" not in found.lower():
            return found
        return None
    return shutil.which("bash") or ("/bin/bash" if os.path.isfile("/bin/bash") else None)


BASH = _find_bash()


def _to_bash_path(p: Path | str) -> str:
    s = str(p)
    if sys.platform == "win32":
        s = s.replace("\\", "/")
        if len(s) >= 2 and s[1] == ":":
            return f"/{s[0].lower()}{s[2:]}"
    return s


def _make_tar_gz(dest: Path, members: list[tuple[str, bytes | str, str]]) -> str:
    """Create a tar.gz with entries of kind 'file', 'symlink', or 'dir' and return SHA-256 hex."""
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name, data, kind in members:
            ti = tarfile.TarInfo(name=name)
            if kind == "file":
                raw = data if isinstance(data, bytes) else data.encode("utf-8")
                ti.size = len(raw)
                ti.mode = 0o755
                tf.addfile(ti, io.BytesIO(raw))
            elif kind == "symlink":
                ti.type = tarfile.SYMTYPE
                ti.linkname = data if isinstance(data, str) else data.decode("utf-8")
                tf.addfile(ti)
            elif kind == "dir":
                ti.type = tarfile.DIRTYPE
                ti.mode = 0o755
                tf.addfile(ti)
    raw_bytes = buf.getvalue()
    dest.write_bytes(raw_bytes)
    return hashlib.sha256(raw_bytes).hexdigest()


FAKE_OXIDESWARM = """#!/bin/sh
cmd=$1
shift
case "$cmd" in
  --version) echo "oxideswarm 0.4.11-test" ;;
  join)
    mkdir -p "${OXIDESWARM_HOME:-.}"
    printf '0000000000000000\\n' > "${OXIDESWARM_HOME:-.}/cluster.secret"
    exit 0 ;;
  worker)
    sleep 10 &
    child=$!
    trap 'kill "$child" 2>/dev/null || true; exit 0' TERM INT
    wait "$child" 2>/dev/null || true
    exit 0 ;;
  workers)
    printf '[\\n  {\\n    "name": "%s",\\n    "status": "state:connected"\\n  }\\n]\\n' "${FAKE_WORKER_NAME:-ok-worker}" ;;
  doctor)
    echo "doctor ok" ;;
  *)
    exit 0 ;;
esac
"""


def _prepare_kit(
    kit_dir: Path,
    *,
    archive_name: str = "oxideswarm-0.4.11-x86_64-unknown-linux-gnu.tar.gz",
    members: list[tuple[str, bytes | str, str]] | None = None,
    sums_override: str | None = None,
    v1_client_only: bool = False,
) -> Path:
    kit_dir.mkdir(parents=True, exist_ok=True)
    shutil.copy2(SCRIPT, kit_dir / "install.sh")
    arch_dir = kit_dir / "archives"
    arch_dir.mkdir(exist_ok=True)
    if members is None:
        members = [("oxideswarm-0.4.11/oxideswarm", FAKE_OXIDESWARM.encode("utf-8"), "file")]
    sha = _make_tar_gz(arch_dir / archive_name, members)
    if sums_override is not None:
        (arch_dir / "SHA256SUMS").write_bytes(sums_override.encode("utf-8"))
    else:
        (arch_dir / "SHA256SUMS").write_text(f"{sha}  {archive_name}\n", encoding="utf-8", newline="\n")
    if v1_client_only:
        (kit_dir / "invite.oxs").write_bytes(b"OXSINV01fake")
        (kit_dir / "kit.json").write_text(
            json.dumps({"kit_format": 1, "version": "0.4.11", "roles": ["client"], "workspaces": False}),
            encoding="utf-8",
            newline="\n",
        )
    else:
        (kit_dir / "join.token").write_text("OXS-FAKE-TOKEN\n", encoding="utf-8", newline="\n")
    return kit_dir / "install.sh"


def _run_install(
    script: Path,
    args: list[str],
    *,
    home: Path,
    bash_env_code: str = "",
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    assert BASH is not None
    env = os.environ.copy()
    env["HOME"] = _to_bash_path(home)
    env["XDG_CONFIG_HOME"] = _to_bash_path(home / ".config")
    env["XDG_DATA_HOME"] = _to_bash_path(home / ".local" / "share")
    env["OXIDESWARM_USB_ONLINE_SUMS_URL"] = "off"
    env["OXIDESWARM_USB_ONLINE_UPDATE"] = "off"
    env["OXIDESWARM_USB_CPU_INFO"] = "total=8 perf=4 battery=0"
    env["OXIDESWARM_USB_MACHINE_ID"] = "test-machine-id-01"
    if extra_env:
        env.update(extra_env)

    if bash_env_code:
        bash_env_file = home / "_bash_env.sh"
        bash_env_file.write_text(bash_env_code, encoding="utf-8", newline="\n")
        env["BASH_ENV"] = _to_bash_path(bash_env_file)
    else:
        env.pop("BASH_ENV", None)

    out_file = home / "_inst_stdout.txt"
    with out_file.open("w+", encoding="utf-8") as fh:
        proc = subprocess.Popen(
            [BASH, _to_bash_path(script), *args],
            stdin=subprocess.DEVNULL,
            stdout=fh,
            stderr=subprocess.STDOUT,
            env=env,
        )
        try:
            rc = proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            raise
    output = out_file.read_text(encoding="utf-8", errors="replace")
    return subprocess.CompletedProcess(
        args=[BASH, _to_bash_path(script), *args],
        returncode=rc,
        stdout=output,
        stderr="",
    )


def test_install_sh_static_syntax_and_guards() -> None:
    text = SCRIPT.read_text(encoding="utf-8")
    assert "\r\n" not in text, "install.sh must keep LF line endings"
    if BASH is not None:
        res = subprocess.run(
            [BASH, "-n", _to_bash_path(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert res.returncode == 0, res.stderr
    assert "xml_escape()" in text
    assert "validate_tar_archive()" in text
    assert "read_valid_pid()" in text
    assert "--proto-redir =https" in text
    assert "--tlsv1.2" in text
    assert "{64}" not in text, "use portable length(h) == 64 instead of awk interval {64}"


@pytest.mark.skipif(BASH is None, reason="bash not available")
def test_install_sh_cli_name_checksum_tar_pid_and_xml_guards() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-inst-guards-") as td:
        tmp = Path(td)
        home = tmp / "home"
        home.mkdir()
        linux_uname = "uname() { if [ \"$1\" = -s ]; then echo Linux; else echo x86_64; fi; }\n"

        # 1. --name injection & empty values are rejected before installation.
        kit_basic = _prepare_kit(tmp / "kit-basic")
        for bad_name in ("", "a b", "bad;id", "bad --master evil", "../evil", "bad$(id)", "bad'q"):
            r = _run_install(
                kit_basic,
                ["--install-root", _to_bash_path(tmp / "root-bad-name"), "--name", bad_name, "--no-autostart"],
                home=home,
                bash_env_code=linux_uname,
            )
            assert r.returncode != 0, f"Accepted unsafe --name {bad_name!r}: {r.stdout}"
            assert "name" in r.stdout.lower(), r.stdout
        # Also verify embedded newline inside --name (passed inside bash so MSYS2 argv doesn't split it).
        r_nl = subprocess.run(
            [
                BASH,
                "-c",
                f'"{_to_bash_path(kit_basic)}" --install-root "{_to_bash_path(tmp / "root-bad-nl")}" --name "$(printf "bad\\nline")" --no-autostart',
            ],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert r_nl.returncode != 0, r_nl.stdout + r_nl.stderr
        assert "name" in (r_nl.stdout + r_nl.stderr).lower(), r_nl.stdout + r_nl.stderr

        # 2. Conflicting --workspaces + --no-workspaces and unsafe --install-root are rejected.
        r_ws = _run_install(
            kit_basic,
            ["--install-root", _to_bash_path(tmp / "root-ws"), "--workspaces", "--no-workspaces"],
            home=home,
            bash_env_code=linux_uname,
        )
        assert r_ws.returncode != 0, r_ws.stdout
        assert "workspaces" in r_ws.stdout.lower(), r_ws.stdout

        for bad_root in ("", "/"):
            r_rt = _run_install(
                kit_basic,
                ["--install-root", bad_root, "--no-autostart"],
                home=home,
                bash_env_code=linux_uname,
            )
            assert r_rt.returncode != 0, f"Accepted unsafe --install-root {bad_root!r}: {r_rt.stdout}"

        # 3. Conflicting duplicate SHA256SUMS entries are rejected even when the first matches.
        arch_name = "oxideswarm-0.4.11-x86_64-unknown-linux-gnu.tar.gz"
        kit_dup = tmp / "kit-dup"
        inst_dup = _prepare_kit(kit_dup, archive_name=arch_name)
        good_sha = hashlib.sha256((kit_dup / "archives" / arch_name).read_bytes()).hexdigest()
        (kit_dup / "archives" / "SHA256SUMS").write_text(
            f"{good_sha}  {arch_name}\n{'f' * 64}  {arch_name}\n",
            encoding="utf-8",
            newline="\n",
        )
        r_dup = _run_install(
            inst_dup,
            ["--install-root", _to_bash_path(tmp / "root-dup"), "--name", "dup-test", "--no-autostart"],
            home=home,
            bash_env_code=linux_uname,
        )
        assert r_dup.returncode != 0, r_dup.stdout
        assert "conflict" in r_dup.stdout.lower(), r_dup.stdout

        # 4. CRLF SHA256SUMS with '*' prefix works on client-only v1 kit.
        kit_crlf = tmp / "kit-crlf"
        inst_crlf = _prepare_kit(kit_crlf, archive_name=arch_name, v1_client_only=True)
        crlf_sha = hashlib.sha256((kit_crlf / "archives" / arch_name).read_bytes()).hexdigest().upper()
        (kit_crlf / "archives" / "SHA256SUMS").write_bytes(f"{crlf_sha} *{arch_name}\r\n".encode("utf-8"))
        root_crlf = tmp / "root-crlf"
        r_crlf = _run_install(
            inst_crlf,
            ["--install-root", _to_bash_path(root_crlf), "--name", "crlf-ok", "--no-autostart"],
            home=home,
            bash_env_code=linux_uname,
        )
        assert r_crlf.returncode == 0, r_crlf.stdout
        assert (root_crlf / "bin" / "oxideswarm").is_file()

        # 5. Archive containing path traversal ('../evil') or symlink member is refused BEFORE extraction.
        for label, bad_members in (
            (
                "traversal",
                [
                    ("oxideswarm-0.4.11/oxideswarm", FAKE_OXIDESWARM.encode("utf-8"), "file"),
                    ("../escape.txt", b"pwn", "file"),
                ],
            ),
            (
                "abs",
                [
                    ("oxideswarm-0.4.11/oxideswarm", FAKE_OXIDESWARM.encode("utf-8"), "file"),
                    ("/tmp/abs-evil", b"pwn", "file"),
                ],
            ),
            (
                "symlink",
                [
                    ("oxideswarm-0.4.11/oxideswarm", "/etc/passwd", "symlink"),
                ],
            ),
        ):
            kit_bad_tar = tmp / f"kit-tar-{label}"
            inst_bad_tar = _prepare_kit(kit_bad_tar, archive_name=arch_name, members=bad_members, v1_client_only=True)
            root_tar = tmp / f"root-tar-{label}"
            r_tar = _run_install(
                inst_bad_tar,
                ["--install-root", _to_bash_path(root_tar), "--name", f"tar-{label}", "--no-autostart"],
                home=home,
                bash_env_code=linux_uname,
            )
            assert r_tar.returncode != 0, f"Accepted unsafe tar ({label}): {r_tar.stdout}"
            assert not (root_tar / "bin" / "oxideswarm").exists()

        # 6. macOS LaunchAgent plist properly XML-escapes '&' in install root (valid XML!).
        mac_arch = "oxideswarm-0.4.11-aarch64-apple-darwin.tar.gz"
        kit_mac = _prepare_kit(tmp / "kit-mac", archive_name=mac_arch)
        root_amp = tmp / "R&D" / "OxideSwarm"
        mac_log = tmp / "mac_launchctl.log"
        mac_stubs = f"""
uname() {{ if [ "$1" = -s ]; then echo Darwin; else echo arm64; fi; }}
id() {{ echo 501; }}
launchctl() {{ printf 'launchctl %s\\n' "$*" >> "{_to_bash_path(mac_log)}"; return 0; }}
"""
        r_mac = _run_install(
            kit_mac,
            ["--install-root", _to_bash_path(root_amp), "--name", "mac-xml"],
            home=home,
            bash_env_code=mac_stubs,
            extra_env={"FAKE_WORKER_NAME": "mac-xml"},
        )
        assert r_mac.returncode == 0, r_mac.stdout
        plist_path = home / "Library" / "LaunchAgents" / "com.oxideswarm.usb-worker.plist"
        assert plist_path.is_file()
        plist_text = plist_path.read_text(encoding="utf-8")
        assert "&amp;" in plist_text, plist_text
        # Must parse cleanly as strict XML!
        parsed = ET.fromstring(plist_text)
        strings = [el.text or "" for el in parsed.findall(".//string")]
        assert any("R&D/OxideSwarm/bin/oxideswarm" in s for s in strings), strings

        # 7. Malicious worker.pid (-1) on --update must NEVER call kill -1.
        upd_root = tmp / "root-bad-pid"
        (upd_root / "bin").mkdir(parents=True)
        (upd_root / "home").mkdir(parents=True)
        (upd_root / "run").mkdir(parents=True)
        (upd_root / "logs").mkdir(parents=True)
        exe = upd_root / "bin" / "oxideswarm"
        exe.write_text(FAKE_OXIDESWARM, encoding="utf-8", newline="\n")
        try:
            exe.chmod(0o755)
        except OSError:
            pass
        (upd_root / "run" / "worker.pid").write_text("-1\n", encoding="utf-8", newline="\n")
        kill_log = tmp / "kill_check.log"
        kit_upd = _prepare_kit(tmp / "kit-upd", archive_name=arch_name, v1_client_only=True)
        upd_stubs = f"""
uname() {{ if [ "$1" = -s ]; then echo Linux; else echo x86_64; fi; }}
ps() {{ printf 'ps %s\\n' "$*" >> "{_to_bash_path(kill_log)}"; echo "{_to_bash_path(upd_root)}/bin/oxideswarm worker"; }}
kill() {{ printf 'kill %s\\n' "$*" >> "{_to_bash_path(kill_log)}"; }}
"""
        r_upd = _run_install(
            kit_upd,
            ["--update", "--offline", "--install-root", _to_bash_path(upd_root), "--name", "upd-ok", "--no-autostart"],
            home=home,
            bash_env_code=upd_stubs,
        )
        assert r_upd.returncode == 0, r_upd.stdout
        assert not kill_log.exists(), f"Bad PID -1 triggered ps/kill: {kill_log.read_text()}"


@pytest.mark.skipif(BASH is None, reason="bash not available")
def test_install_sh_refuses_symlinks() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-inst-sym-") as td:
        tmp = Path(td)
        home = tmp / "home"
        home.mkdir()
        target = tmp / "real-target"
        target.mkdir()
        link = tmp / "sym-root"
        try:
            os.symlink(target, link, target_is_directory=True)
        except OSError:
            pytest.skip("os.symlink requires privilege on this host")

        kit = _prepare_kit(tmp / "kit-sym", v1_client_only=True)
        linux_uname = "uname() { if [ \"$1\" = -s ]; then echo Linux; else echo x86_64; fi; }\n"
        r = _run_install(
            kit,
            ["--install-root", _to_bash_path(link), "--name", "sym-test", "--no-autostart"],
            home=home,
            bash_env_code=linux_uname,
        )
        assert r.returncode != 0, r.stdout
        assert "symlink" in r.stdout.lower(), r.stdout
        assert not (target / "bin").exists(), "Installer wrote through symlinked install root!"
