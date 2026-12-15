"""Regression tests for scripts/mode.sh bash 3.2, CLI, stderr, and symlink guards."""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "scripts" / "mode.sh"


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


def _run_mode(
    script: Path,
    args: list[str],
    *,
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    assert BASH is not None
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    return subprocess.run(
        [BASH, _to_bash_path(script), *args],
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        env=env,
        timeout=20,
    )


def test_mode_sh_static_bash32_and_guards() -> None:
    text = SCRIPT.read_text(encoding="utf-8")
    assert "\r\n" not in text, "scripts/mode.sh must use LF line endings"
    if BASH is not None:
        res = subprocess.run(
            [BASH, "-n", _to_bash_path(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert res.returncode == 0, res.stderr
    # Under bash 3.2 with set -u, bare "$@" crashes when $# == 0; require ${1+"$@"} everywhere
    # outside `for arg in "$@"` (which is only safe if guarded or written `for arg in ${1+"$@"}`).
    bare_at = [
        line.strip()
        for line in text.splitlines()
        if not line.lstrip().startswith("#") and '"$@"' in line and '${1+"$@"}' not in line
    ]
    assert not bare_at, f'Found bash-3.2 unsafe bare "$@" lines: {bare_at}'
    assert "CARGO_TARGET_DIR" in text
    assert "[[ -L " in text


@pytest.mark.skipif(BASH is None, reason="bash not available")
def test_mode_sh_stderr_flaky_bounds_json_and_target_dir() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-mode-guards-") as td:
        tmp = Path(td)
        ws = tmp / "ws"
        (ws / "scripts").mkdir(parents=True)
        script_copy = ws / "scripts" / "mode.sh"
        shutil.copy2(SCRIPT, script_copy)

        custom_target = tmp / "custom-target"
        debug_dir = custom_target / "debug"
        debug_dir.mkdir(parents=True)
        fake_bin = debug_dir / "ox-mode"
        fake_bin.write_text(
            '#!/bin/sh\nprintf \'{"argv":"%s"}\\n\' "$*"\n',
            encoding="utf-8",
            newline="\n",
        )
        try:
            fake_bin.chmod(0o755)
        except OSError:
            pass
        base_env = {"CARGO_TARGET_DIR": _to_bash_path(custom_target)}

        # 1. Invalid mode and invalid actions must exit non-zero and write error to stderr (not stdout).
        r_bad_mode = _run_mode(script_copy, ["bogus-mode"], extra_env=base_env)
        assert r_bad_mode.returncode != 0
        assert r_bad_mode.stdout.strip() == "", f"Error leaked to stdout: {r_bad_mode.stdout!r}"
        assert "invalid workflow mode" in r_bad_mode.stderr.lower(), r_bad_mode.stderr

        for mode_name in ("test", "dev", "doc", "research"):
            r_bad_act = _run_mode(script_copy, [mode_name, "bogus-action"], extra_env=base_env)
            assert r_bad_act.returncode != 0
            assert "unknown" in r_bad_act.stderr.lower(), f"{mode_name} error not on stderr: {r_bad_act.stderr!r}"

        # 2. Zero / leading-zero / huge flaky iterations rejected cleanly on stderr.
        for bad_iters in ("0", "00", "999999"):
            r_flaky = _run_mode(script_copy, ["test", "flaky", bad_iters], extra_env=base_env)
            assert r_flaky.returncode != 0, f"Accepted flaky iterations={bad_iters!r}"
            assert "iteration" in r_flaky.stderr.lower(), r_flaky.stderr

        # 3. Zero-arg mode invocations work cleanly (critical for macOS bash 3.2 set -u!) and respect CARGO_TARGET_DIR.
        for mode_name, expected in (
            ("test", "test quick"),
            ("dev", "dev fast"),
            ("doc", "doc verify"),
            ("research", "research profile"),
        ):
            r_ok = _run_mode(script_copy, [mode_name], extra_env=base_env)
            assert r_ok.returncode == 0, f"{mode_name} failed: {r_ok.stdout}\n{r_ok.stderr}"
            assert expected in r_ok.stdout, r_ok.stdout

        # 4. --json suppresses decorative banners on stdout so output is pure JSON.
        r_json = _run_mode(script_copy, ["test", "flaky", "3", "--json"], extra_env=base_env)
        assert r_json.returncode == 0, r_json.stderr
        assert r_json.stdout.strip() == '{"argv":"test flaky --iterations 3 --json"}', r_json.stdout
