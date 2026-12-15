"""Regression tests for packaging/usb/uninstall.sh security and CLI guards."""

from __future__ import annotations

import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "packaging" / "usb" / "uninstall.sh"


def _find_bash() -> str | None:
    if sys.platform == "win32":
        candidates = [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
        ]
        for cand in candidates:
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


def _make_fake_install(root: Path) -> None:
    (root / "bin").mkdir(parents=True, exist_ok=True)
    (root / "home").mkdir(parents=True, exist_ok=True)
    (root / "run").mkdir(parents=True, exist_ok=True)
    (root / "logs").mkdir(parents=True, exist_ok=True)
    bin_path = root / "bin" / "oxideswarm"
    bin_path.write_text("#!/bin/sh\necho fake\n", encoding="utf-8", newline="\n")
    try:
        bin_path.chmod(0o755)
    except OSError:
        pass
    (root / "home" / "node.key").write_text("KEEP-ME\n", encoding="utf-8", newline="\n")
    (root / "home" / "cluster.secret").write_text("SECRET\n", encoding="utf-8", newline="\n")
    (root / "home" / ".hidden-secret").write_text("DOT-SECRET\n", encoding="utf-8", newline="\n")


def _run_uninstall(
    args: list[str],
    *,
    home: Path,
    bash_env_code: str = "",
    stdin_text: str = "",
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    assert BASH is not None
    env = os.environ.copy()
    env["HOME"] = _to_bash_path(home)
    env["XDG_CONFIG_HOME"] = _to_bash_path(home / ".config")
    env["XDG_DATA_HOME"] = _to_bash_path(home / ".local" / "share")
    if extra_env:
        env.update(extra_env)

    bash_env_file: Path | None = None
    if bash_env_code:
        bash_env_file = home / "_bash_env.sh"
        bash_env_file.write_text(bash_env_code, encoding="utf-8", newline="\n")
        env["BASH_ENV"] = _to_bash_path(bash_env_file)
    else:
        env.pop("BASH_ENV", None)

    out_file = home / "_stdout.txt"
    with out_file.open("w+", encoding="utf-8") as fh:
        proc = subprocess.Popen(
            [BASH, _to_bash_path(SCRIPT), *args],
            stdin=subprocess.PIPE,
            stdout=fh,
            stderr=subprocess.STDOUT,
            env=env,
        )
        assert proc.stdin is not None
        try:
            if stdin_text:
                proc.stdin.write(stdin_text.encode("utf-8"))
            proc.stdin.close()
            rc = proc.wait(timeout=30)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)
            raise
    output = out_file.read_text(encoding="utf-8", errors="replace")
    return subprocess.CompletedProcess(
        args=[BASH, _to_bash_path(SCRIPT), *args],
        returncode=rc,
        stdout=output,
        stderr="",
    )


def test_uninstall_sh_static_syntax_and_guards() -> None:
    text = SCRIPT.read_text(encoding="utf-8")
    assert "\r\n" not in text, "uninstall.sh must keep LF line endings"
    if BASH is not None:
        res = subprocess.run(
            [BASH, "-n", _to_bash_path(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert res.returncode == 0, res.stderr
    assert "-h|--help" in text
    assert "[ -L " in text


@pytest.mark.skipif(BASH is None, reason="bash not available")
def test_uninstall_sh_cli_eof_pid_autostart_and_keep_key_guards() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-uninst-guards-") as td:
        tmp = Path(td)
        home = tmp / "home"
        home.mkdir()

        # 1. -h / --help exits 0 with usage.
        for flag in ("-h", "--help"):
            r = _run_uninstall([flag], home=home)
            assert r.returncode == 0, f"{flag} failed: {r.stdout}"
            assert "uninstall.sh" in r.stdout, r.stdout

        # 2. Empty --install-root and root '/' are rejected cleanly.
        r_empty = _run_uninstall(["--install-root", "", "--yes"], home=home)
        assert r_empty.returncode != 0, r_empty.stdout
        assert "empty" in r_empty.stdout.lower() or "invalid" in r_empty.stdout.lower(), r_empty.stdout

        r_root = _run_uninstall(["--install-root", "/", "--yes"], home=home)
        assert r_root.returncode != 0, r_root.stdout
        assert "root" in r_root.stdout.lower() or "refus" in r_root.stdout.lower(), r_root.stdout

        # 3. EOF on interactive confirmation exits 0 without deleting anything.
        inst_eof = tmp / "inst-eof"
        _make_fake_install(inst_eof)
        r_eof = _run_uninstall(["--install-root", _to_bash_path(inst_eof)], home=home, stdin_text="")
        assert r_eof.returncode == 0, r_eof.stdout
        assert "Nothing removed" in r_eof.stdout, r_eof.stdout
        assert (inst_eof / "bin" / "oxideswarm").is_file()

        # 4. macOS LaunchAgent belonging to ANOTHER install is NOT booted out or deleted.
        inst_other = tmp / "inst-mac-trial"
        _make_fake_install(inst_other)
        la_dir = home / "Library" / "LaunchAgents"
        la_dir.mkdir(parents=True, exist_ok=True)
        plist = la_dir / "com.oxideswarm.usb-worker.plist"
        plist.write_text(
            "<plist><string>/Users/owner/Primary/bin/oxideswarm</string></plist>\n",
            encoding="utf-8",
            newline="\n",
        )
        call_log = tmp / "mac_calls.log"
        mac_stubs = f"""
uname() {{ echo Darwin; }}
id() {{ echo 501; }}
launchctl() {{ printf 'launchctl %s\\n' "$*" >> "{_to_bash_path(call_log)}"; }}
"""
        r_mac = _run_uninstall(
            ["--install-root", _to_bash_path(inst_other), "--yes"],
            home=home,
            bash_env_code=mac_stubs,
        )
        assert r_mac.returncode == 0, r_mac.stdout
        assert not inst_other.exists()
        assert plist.is_file(), "Foreign macOS LaunchAgent plist was deleted!"
        assert not call_log.exists(), f"launchctl was called for foreign plist: {call_log.read_text()}"

        # 5. Linux systemd unit & prefix-matching XDG desktop belonging to ANOTHER install stay untouched.
        inst_lin = tmp / "ox"
        _make_fake_install(inst_lin)
        unit_dir = home / ".config" / "systemd" / "user"
        unit_dir.mkdir(parents=True, exist_ok=True)
        unit = unit_dir / "oxideswarm-usb-worker.service"
        unit.write_text(
            "[Service]\nExecStart=/opt/primary/bin/oxideswarm worker\n",
            encoding="utf-8",
            newline="\n",
        )
        xdg_dir = home / ".config" / "autostart"
        xdg_dir.mkdir(parents=True, exist_ok=True)
        xdg = xdg_dir / "oxideswarm-usb-worker.desktop"
        # Prefix-collision trap: inst_lin is ".../ox", foreign desktop points to ".../ox2/start-worker.sh".
        xdg.write_text(
            f'[Desktop Entry]\nExec="{_to_bash_path(tmp / "ox2")}/start-worker.sh"\n',
            encoding="utf-8",
            newline="\n",
        )
        lin_log = tmp / "lin_calls.log"
        lin_stubs = f"""
uname() {{ echo Linux; }}
systemctl() {{ printf 'systemctl %s\\n' "$*" >> "{_to_bash_path(lin_log)}"; }}
"""
        r_lin = _run_uninstall(
            ["--install-root", _to_bash_path(inst_lin), "--yes"],
            home=home,
            bash_env_code=lin_stubs,
        )
        assert r_lin.returncode == 0, r_lin.stdout
        assert not inst_lin.exists()
        assert unit.is_file(), "Foreign systemd user unit was deleted!"
        assert not lin_log.exists(), f"systemctl was called for foreign unit: {lin_log.read_text()}"
        assert xdg.is_file(), "Prefix-colliding foreign XDG desktop entry was deleted!"

        # 6. Malicious PID values (-1, 0, 1, -9) must NEVER invoke ps or kill.
        for bad_pid in ("-1", "0", "1", "-9", "123;id"):
            inst_pid = tmp / f"inst-pid-{abs(hash(bad_pid)) % 100000}"
            _make_fake_install(inst_pid)
            (inst_pid / "run" / "worker.pid").write_text(f"{bad_pid}\n", encoding="utf-8", newline="\n")
            pid_log = tmp / f"pid_{abs(hash(bad_pid)) % 100000}.log"
            pid_stubs = f"""
uname() {{ echo Linux; }}
ps() {{ printf 'ps %s\\n' "$*" >> "{_to_bash_path(pid_log)}"; echo "{_to_bash_path(inst_pid)}/bin/oxideswarm worker"; }}
kill() {{ printf 'kill %s\\n' "$*" >> "{_to_bash_path(pid_log)}"; }}
"""
            r_pid = _run_uninstall(
                ["--install-root", _to_bash_path(inst_pid), "--yes"],
                home=home,
                bash_env_code=pid_stubs,
            )
            assert r_pid.returncode == 0, r_pid.stdout
            assert not pid_log.exists(), f"Bad PID {bad_pid!r} triggered ps/kill: {pid_log.read_text()}"

        # 7. --keep-key removes regular files AND dotfiles in home/ while preserving node.key.
        inst_keep = tmp / "inst-keep"
        _make_fake_install(inst_keep)
        r_keep = _run_uninstall(
            ["--install-root", _to_bash_path(inst_keep), "--yes", "--keep-key"],
            home=home,
            bash_env_code="uname() { echo Linux; }\n",
        )
        assert r_keep.returncode == 0, r_keep.stdout
        assert (inst_keep / "home" / "node.key").is_file()
        assert (inst_keep / "home" / "node.key").read_text(encoding="utf-8") == "KEEP-ME\n"
        assert not (inst_keep / "home" / "cluster.secret").exists()
        assert not (inst_keep / "home" / ".hidden-secret").exists(), "--keep-key leaked dotfile in home/"
        assert not (inst_keep / "bin").exists()

        # 8. Owned autostart entries (macOS plist, Linux systemd + XDG) and valid PID > 1 ARE cleaned up.
        inst_owned_mac = tmp / "inst-owned-mac"
        _make_fake_install(inst_owned_mac)
        plist.write_text(
            f"<plist><string>{_to_bash_path(inst_owned_mac)}/bin/oxideswarm</string></plist>\n",
            encoding="utf-8",
            newline="\n",
        )
        owned_mac_log = tmp / "owned_mac.log"
        r_owned_mac = _run_uninstall(
            ["--install-root", _to_bash_path(inst_owned_mac) + "/", "--yes"],
            home=home,
            bash_env_code=f"""
uname() {{ echo Darwin; }}
id() {{ echo 501; }}
launchctl() {{ printf 'launchctl %s\\n' "$*" >> "{_to_bash_path(owned_mac_log)}"; }}
""",
        )
        assert r_owned_mac.returncode == 0, r_owned_mac.stdout
        assert not plist.exists(), "Owned macOS plist should have been removed"
        assert "launchctl bootout gui/501/com.oxideswarm.usb-worker" in owned_mac_log.read_text(encoding="utf-8")

        inst_owned_lin = tmp / "inst-owned-lin"
        _make_fake_install(inst_owned_lin)
        (inst_owned_lin / "run" / "worker.pid").write_text("4242\r\n", encoding="utf-8", newline="\n")
        unit.write_text(
            f"[Service]\nExecStart={_to_bash_path(inst_owned_lin)}/bin/oxideswarm worker\n",
            encoding="utf-8",
            newline="\n",
        )
        xdg.write_text(
            f'[Desktop Entry]\nExec="{_to_bash_path(inst_owned_lin)}/start-worker.sh"\n',
            encoding="utf-8",
            newline="\n",
        )
        owned_lin_log = tmp / "owned_lin.log"
        r_owned_lin = _run_uninstall(
            ["--install-root", _to_bash_path(inst_owned_lin), "--yes"],
            home=home,
            bash_env_code=f"""
uname() {{ echo Linux; }}
systemctl() {{ printf 'systemctl %s\\n' "$*" >> "{_to_bash_path(owned_lin_log)}"; }}
ps() {{ echo "{_to_bash_path(inst_owned_lin)}/bin/oxideswarm worker"; }}
kill() {{ printf 'kill %s\\n' "$*" >> "{_to_bash_path(owned_lin_log)}"; }}
sleep() {{ :; }}
""",
        )
        assert r_owned_lin.returncode == 0, r_owned_lin.stdout
        assert not unit.exists(), "Owned systemd unit should have been removed"
        assert not xdg.exists(), "Owned XDG desktop should have been removed"
        log_text = owned_lin_log.read_text(encoding="utf-8")
        assert "systemctl --user disable --now oxideswarm-usb-worker.service" in log_text
        assert "kill 4242" in log_text


@pytest.mark.skipif(BASH is None, reason="bash not available")
def test_uninstall_sh_refuses_symlinks() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-uninst-sym-") as td:
        tmp = Path(td)
        home = tmp / "home"
        home.mkdir()

        probe_target = tmp / "probe_target"
        probe_target.mkdir()
        probe_link = tmp / "probe_link"
        try:
            os.symlink(probe_target, probe_link, target_is_directory=True)
        except OSError:
            pytest.skip("os.symlink requires privilege on this host")

        # 1. Symlink $ROOT must be refused without touching target.
        real_inst = tmp / "real-inst"
        _make_fake_install(real_inst)
        sym_root = tmp / "sym-root"
        os.symlink(real_inst, sym_root, target_is_directory=True)
        r_root_sym = _run_uninstall(
            ["--install-root", _to_bash_path(sym_root), "--yes", "--keep-key"],
            home=home,
            bash_env_code="uname() { echo Linux; }\n",
        )
        assert r_root_sym.returncode != 0, r_root_sym.stdout
        assert "symlink" in r_root_sym.stdout.lower(), r_root_sym.stdout
        assert (real_inst / "bin" / "oxideswarm").is_file(), "Target install was modified through symlink!"

        # 2. Symlink $ROOT/home must be refused with --keep-key so outside directory is untouched.
        inst_sym_home = tmp / "inst-sym-home"
        _make_fake_install(inst_sym_home)
        victim = tmp / "victim-dir"
        victim.mkdir()
        (victim / "precious.txt").write_text("DO-NOT-DELETE\n", encoding="utf-8", newline="\n")
        (victim / "node.key").write_text("K\n", encoding="utf-8", newline="\n")
        shutil.rmtree(inst_sym_home / "home")
        os.symlink(victim, inst_sym_home / "home", target_is_directory=True)
        r_home_sym = _run_uninstall(
            ["--install-root", _to_bash_path(inst_sym_home), "--yes", "--keep-key"],
            home=home,
            bash_env_code="uname() { echo Linux; }\n",
        )
        assert r_home_sym.returncode != 0, r_home_sym.stdout
        assert (victim / "precious.txt").is_file(), "Symlinked home/ target was deleted!"

        # 3. Broken symlink inside home/ is cleaned up under --keep-key.
        inst_broken = tmp / "inst-broken"
        _make_fake_install(inst_broken)
        os.symlink(tmp / "nonexistent-target", inst_broken / "home" / "dangling.link")
        r_broken = _run_uninstall(
            ["--install-root", _to_bash_path(inst_broken), "--yes", "--keep-key"],
            home=home,
            bash_env_code="uname() { echo Linux; }\n",
        )
        assert r_broken.returncode == 0, r_broken.stdout
        assert not (inst_broken / "home" / "dangling.link").is_symlink()
        assert (inst_broken / "home" / "node.key").is_file()
