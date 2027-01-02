#!/usr/bin/env python3
"""Classify changed files on a pull request to trim docs-only macOS/Windows CI runs."""
import argparse
import errno
import json
import os
import stat
import subprocess
import sys

ALL_OS = ["ubuntu-latest", "macos-latest", "windows-latest"]
UNIX_OS = ["ubuntu-latest", "macos-latest"]
PR_WORKSPACE_OS = ["ubuntu-latest", "windows-latest"]
DOCS_ONLY_OS = ["ubuntu-latest"]
GIT_TIMEOUT_SECS = 30
ANDROID_PATH_PREFIXES = (
    "packaging/android/",
    "crates/android_bridge/",
    "crates/control/",
    "crates/control_bridge/",
    "crates/worker/",
    "crates/core/",
)
ANDROID_EXACT_PATHS = (
    ".github/workflows/ci.yml",
    ".github/workflows/android.yml",
    "scripts/ci_changes.py",
)


def is_android_path(path: str) -> bool:
    """Return True when a relative repo path affects the Android app build job (AND-1, design 0128)."""
    if not path or "\\" in path or path.startswith("/"):
        return False
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in path):
        return False
    norm = path.replace("\\", "/")
    parts = norm.split("/")
    if any(part in ("", ".", "..") for part in parts):
        return False
    return norm in ANDROID_EXACT_PATHS or any(norm.startswith(p) for p in ANDROID_PATH_PREFIXES)


def needs_android(paths) -> bool:
    """Fail closed: run the Android app job when paths are unknown/empty or touch an Android input."""
    if paths is None:
        return True
    items = list(paths)
    if not items:
        return True
    return any(is_android_path(p) for p in items)


def is_doc_path(path: str) -> bool:
    """Return True only when a relative repo path is strictly documentation or benchmark results."""
    if not path or "\\" in path or path.startswith("/"):
        return False
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in path):
        return False
    norm = path.replace("\\", "/")
    parts = norm.split("/")
    if any(part in ("", ".", "..") for part in parts):
        return False
    if norm.endswith(".md"):
        return True
    if parts[0] == "docs" and len(parts) >= 2:
        return True
    if parts[0] == "benchmarks" and len(parts) >= 3 and "results" in parts[1:-1]:
        return True
    return False


def is_docs_only(paths) -> bool:
    """Fail closed: return True only for a non-empty iterable where every path is doc-only."""
    if not paths:
        return False
    items = list(paths)
    return bool(items) and all(is_doc_path(p) for p in items)


def compute_outputs(event_name: str, paths) -> dict[str, str]:
    """Compute GitHub Actions outputs (`docs_only`, `os_all`, `os_unix`, `os_workspace`, `macos_tier`, `run_android`).

    - Docs-only `pull_request`: Linux only (`macos_tier=none`).
    - Code `pull_request` (including ambiguous/empty diffs, fail-closed): full Linux & Windows
      matrices plus the reduced macOS set (`os_workspace` omits `macos-latest`, `macos_tier=pr-reduced`).
    - Any non-PR event (`push` on `master` or `release/*`, `workflow_dispatch`, etc.): full
      three-OS matrix everywhere (`os_workspace=ALL_OS`, `macos_tier=full`).
    - `run_android`: `true` on non-PR events, on ambiguous/empty PR diffs (fail-closed), or when a PR
      touches `packaging/android/`, `crates/android_bridge/`, `crates/worker/`, `crates/core/`, or
      the CI workflow/classifier.
    """
    if event_name == "pull_request":
        run_android = "true" if needs_android(paths) else "false"
        if is_docs_only(paths):
            return {
                "docs_only": "true",
                "os_all": json.dumps(DOCS_ONLY_OS),
                "os_unix": json.dumps(DOCS_ONLY_OS),
                "os_workspace": json.dumps(DOCS_ONLY_OS),
                "macos_tier": "none",
                "run_android": run_android,
            }
        return {
            "docs_only": "false",
            "os_all": json.dumps(ALL_OS),
            "os_unix": json.dumps(UNIX_OS),
            "os_workspace": json.dumps(PR_WORKSPACE_OS),
            "macos_tier": "pr-reduced",
            "run_android": run_android,
        }
    return {
        "docs_only": "false",
        "os_all": json.dumps(ALL_OS),
        "os_unix": json.dumps(UNIX_OS),
        "os_workspace": json.dumps(ALL_OS),
        "macos_tier": "full",
        "run_android": "true",
    }


def changed_files_from_pr_merge(cwd: str | None = None) -> list[str] | None:
    """Inspect HEAD^1..HEAD on a GitHub Actions PR merge commit; return None on any ambiguity."""
    try:
        verify = subprocess.run(
            ["git", "rev-parse", "--verify", "--quiet", "HEAD^2"],
            cwd=cwd,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=GIT_TIMEOUT_SECS,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if verify.returncode != 0:
        return None
    try:
        diff = subprocess.run(
            ["git", "diff", "-z", "--name-only", "HEAD^1", "HEAD"],
            cwd=cwd,
            capture_output=True,
            timeout=GIT_TIMEOUT_SECS,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return None
    if diff.returncode != 0:
        return None
    raw = diff.stdout.decode("utf-8", errors="surrogateescape")
    if not raw:
        return []
    return [entry for entry in raw.split("\0") if entry]


def _is_link_or_reparse(st: os.stat_result) -> bool:
    if stat.S_ISLNK(st.st_mode):
        return True
    attrs = getattr(st, "st_file_attributes", 0)
    reparse_flag = getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x0400)
    if attrs and (attrs & reparse_flag):
        return True
    return False


def _append_github_output_checked(raw_path: str, outputs: dict[str, str]) -> None:
    raw = os.fspath(raw_path)
    if not raw or not raw.strip():
        raise ValueError("github-output path must not be empty")
    if raw.endswith(os.sep) or (os.altsep is not None and raw.endswith(os.altsep)):
        raise ValueError(f"github-output path must name a file, not a directory: {raw!r}")
    base = os.path.basename(raw)
    if base in ("", ".", ".."):
        raise ValueError(f"github-output path must name a file: {raw!r}")
    abs_target = os.path.abspath(raw)
    probe = os.path.dirname(abs_target)
    while probe:
        try:
            st = os.lstat(probe)
        except FileNotFoundError:
            next_probe = os.path.dirname(probe)
            if next_probe == probe:
                break
            probe = next_probe
            continue
        if _is_link_or_reparse(st):
            raise ValueError(f"refusing symlink or reparse-point ancestor directory: {probe}")
        if not stat.S_ISDIR(st.st_mode):
            raise ValueError(f"parent path component is not a directory: {probe}")
        break

    if os.path.lexists(abs_target):
        target_st = os.lstat(abs_target)
        if _is_link_or_reparse(target_st):
            raise ValueError(f"refusing symlink or reparse-point github-output path: {abs_target}")
        if not stat.S_ISREG(target_st.st_mode):
            raise ValueError(f"refusing non-regular github-output path: {abs_target}")

    flags = (
        os.O_WRONLY
        | os.O_APPEND
        | os.O_CREAT
        | getattr(os, "O_NOFOLLOW", 0)
        | getattr(os, "O_BINARY", 0)
    )
    try:
        fd = os.open(abs_target, flags, 0o644)
    except OSError as exc:
        if exc.errno in (errno.ELOOP, errno.EISDIR):
            raise ValueError(f"refusing link or directory github-output path: {abs_target}") from exc
        raise
    try:
        fst = os.fstat(fd)
        if not stat.S_ISREG(fst.st_mode):
            raise ValueError(f"refusing non-regular github-output file: {abs_target}")
        payload = "".join(f"{key}={value}\n" for key, value in outputs.items()).encode("utf-8")
        with os.fdopen(fd, "wb") as fh:
            fd = None
            fh.write(payload)
    finally:
        if fd is not None:
            os.close(fd)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--github-output", default=os.environ.get("GITHUB_OUTPUT", ""))
    args = parser.parse_args(argv)

    event_name = os.environ.get("GITHUB_EVENT_NAME", "")
    paths = changed_files_from_pr_merge() if event_name == "pull_request" else None
    outputs = compute_outputs(event_name, paths)

    if args.github_output:
        try:
            _append_github_output_checked(args.github_output, outputs)
        except ValueError as exc:
            print(f"ci_changes: invalid --github-output path: {exc}", file=sys.stderr)
            return 2

    count = 0 if paths is None else len(paths)
    print(
        f"event={event_name or '<unset>'} changed_paths={count} "
        f"docs_only={outputs['docs_only']} macos_tier={outputs['macos_tier']} "
        f"run_android={outputs['run_android']}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
