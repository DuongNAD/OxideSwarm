"""Regression tests for packaging/android/build_android_jni.sh security and CLI guards."""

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
SCRIPT = REPO_ROOT / "packaging" / "android" / "build_android_jni.sh"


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


def _run_script(
    script: Path,
    args: list[str],
    *,
    work_dir: Path,
    bash_env_code: str = "",
    extra_env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    assert BASH is not None
    env = os.environ.copy()
    if extra_env:
        env.update(extra_env)
    if bash_env_code:
        be = work_dir / "_bash_env.sh"
        be.write_text(bash_env_code, encoding="utf-8", newline="\n")
        env["BASH_ENV"] = _to_bash_path(be)
    else:
        env.pop("BASH_ENV", None)
    out_file = work_dir / "_stdout.txt"
    with out_file.open("w+", encoding="utf-8") as fh:
        proc = subprocess.Popen(
            [BASH, _to_bash_path(script), *args],
            stdin=subprocess.DEVNULL,
            stdout=fh,
            stderr=subprocess.STDOUT,
            env=env,
        )
        rc = proc.wait(timeout=20)
    return subprocess.CompletedProcess(
        args=[BASH, _to_bash_path(script), *args],
        returncode=rc,
        stdout=out_file.read_text(encoding="utf-8", errors="replace"),
        stderr="",
    )


def test_build_android_jni_static_no_eval_and_lf() -> None:
    text = SCRIPT.read_text(encoding="utf-8")
    assert "\r\n" not in text, "build_android_jni.sh must use LF line endings"
    if BASH is not None:
        res = subprocess.run(
            [BASH, "-n", _to_bash_path(SCRIPT)],
            capture_output=True,
            text=True,
            timeout=15,
        )
        assert res.returncode == 0, res.stderr
    assert not re.search(r"(?m)^\s*eval\b", text), "build_android_jni.sh must not use eval"
    assert "grep -qxF" in text
    assert "CARGO_TARGET_DIR" in text


@pytest.mark.skipif(BASH is None, reason="bash not available")
def test_build_android_jni_cli_validation_and_safe_execution() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-jni-guards-") as td:
        tmp = Path(td)
        # Copy script into a fake workspace layout so deployment writes stay strictly inside tmp.
        ws = tmp / "ws"
        script_dir = ws / "packaging" / "android"
        script_dir.mkdir(parents=True)
        script_copy = script_dir / "build_android_jni.sh"
        shutil.copy2(SCRIPT, script_copy)

        # 1. Unknown option MUST exit non-zero (regression: usage() used to exit 0!).
        r_unk = _run_script(script_copy, ["--definitely-unknown"], work_dir=tmp)
        assert r_unk.returncode != 0, f"Unknown flag exited 0: {r_unk.stdout}"

        # 2. -h / --help exits 0.
        r_help = _run_script(script_copy, ["--help"], work_dir=tmp)
        assert r_help.returncode == 0, r_help.stdout

        # 3. Missing values for --target / --api-level / --features fail cleanly (not unbound variable).
        for flag in ("--target", "--api-level", "--features"):
            r_miss = _run_script(script_copy, [flag], work_dir=tmp)
            assert r_miss.returncode != 0, r_miss.stdout
            assert "unbound variable" not in r_miss.stdout.lower(), r_miss.stdout

        # 4. Unsafe --target, --api-level, --features values are rejected before cargo/export.
        pwn_marker = tmp / "pwned.txt"
        bad_cases = [
            (["--dry-run", "--target", ""], "empty target"),
            (["--dry-run", "--target", "../evil"], "traversal target"),
            (["--dry-run", "--target", f"aarch64-linux-android;touch {_to_bash_path(pwn_marker)}"], "shell target"),
            (["--dry-run", "--api-level", "0"], "zero api"),
            (["--dry-run", "--api-level", "-5"], "neg api"),
            (["--dry-run", "--api-level", "24abc"], "non-numeric api"),
            (["--dry-run", "--features", ""], "empty features"),
            (["--dry-run", "--features", f"feat;touch {_to_bash_path(pwn_marker)}"], "shell features"),
            (["--dry-run", "--features", "--release"], "leading-dash features"),
            (["--dry-run", "--features", "$(id)"], "cmdsub features"),
        ]
        for argv, desc in bad_cases:
            r_bad = _run_script(script_copy, argv, work_dir=tmp)
            assert r_bad.returncode != 0, f"Accepted {desc}: {r_bad.stdout}"
            assert not pwn_marker.exists(), f"Command injection ran for {desc}!"

        # 5. Valid --dry-run succeeds cleanly with stubbed cargo + rustup.
        stubs = """
cargo() {
  if [ "$1" = "--version" ]; then echo "cargo 1.96.0"; return 0; fi
  printf 'CARGO_ARGS:' >> "$FAKE_CARGO_LOG"
  for a in "$@"; do printf ' [%s]' "$a" >> "$FAKE_CARGO_LOG"; done
  printf '\\n' >> "$FAKE_CARGO_LOG"
  out_dir="${CARGO_TARGET_DIR:-$PWD/target}/aarch64-linux-android/release"
  mkdir -p "$out_dir"
  printf 'FAKE_ELF_SO' > "$out_dir/liboxideworker.so"
}
rustup() {
  echo "aarch64-linux-android (installed)"
}
"""
        r_dry = _run_script(
            script_copy,
            ["--dry-run", "--release", "--target", "aarch64-linux-android", "--api-level", "28", "--features", "feat_a,feat_b"],
            work_dir=tmp,
            bash_env_code=stubs,
        )
        assert r_dry.returncode == 0, r_dry.stdout
        assert "aarch64-linux-android" in r_dry.stdout
        assert "--features feat_a,feat_b" in r_dry.stdout

        # 6. Full fake build with fake NDK + CARGO_TARGET_DIR deploys liboxideworker.so without eval.
        fake_ndk = tmp / "fake-ndk"
        # Populate all three host tags so test passes identically on Linux, macOS, and Windows Git Bash.
        for host_tag in ("linux-x86_64", "darwin-x86_64", "windows-x86_64"):
            bin_dir = fake_ndk / "toolchains" / "llvm" / "prebuilt" / host_tag / "bin"
            bin_dir.mkdir(parents=True, exist_ok=True)
            clang = bin_dir / "aarch64-linux-android28-clang"
            clang.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8", newline="\n")
            try:
                clang.chmod(0o755)
            except OSError:
                pass
        cargo_log = tmp / "cargo.log"
        custom_target = tmp / "custom-target"
        r_build = _run_script(
            script_copy,
            ["--release", "--target", "aarch64-linux-android", "--api-level", "28", "--features", "feat_a,feat_b"],
            work_dir=tmp,
            bash_env_code=stubs,
            extra_env={
                "ANDROID_NDK_HOME": _to_bash_path(fake_ndk),
                "CARGO_TARGET_DIR": _to_bash_path(custom_target),
                "FAKE_CARGO_LOG": _to_bash_path(cargo_log),
            },
        )
        assert r_build.returncode == 0, r_build.stdout
        deployed = script_dir / "app" / "app" / "src" / "main" / "jniLibs" / "arm64-v8a" / "liboxideworker.so"
        assert deployed.is_file()
        assert deployed.read_text(encoding="utf-8") == "FAKE_ELF_SO"
        log_txt = cargo_log.read_text(encoding="utf-8")
        assert "[build] [--target] [aarch64-linux-android] [-p] [rusty_grid_android_bridge] [--release] [--features] [feat_a,feat_b]" in log_txt, log_txt
