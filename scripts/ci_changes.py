#!/usr/bin/env python3
"""Classify changed files on a pull request to trim docs-only macOS/Windows CI runs."""
import argparse
import json
import os
import subprocess
import sys

ALL_OS = ["ubuntu-latest", "macos-latest", "windows-latest"]
UNIX_OS = ["ubuntu-latest", "macos-latest"]
DOCS_ONLY_OS = ["ubuntu-latest"]


def is_doc_path(path: str) -> bool:
    """Return True only when a relative repo path is strictly documentation or benchmark results."""
    if not path or "\\" in path or path.startswith("/"):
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
    """Compute GitHub Actions outputs (`docs_only`, `os_all`, `os_unix`)."""
    docs = event_name == "pull_request" and is_docs_only(paths)
    if docs:
        return {
            "docs_only": "true",
            "os_all": json.dumps(DOCS_ONLY_OS),
            "os_unix": json.dumps(DOCS_ONLY_OS),
        }
    return {
        "docs_only": "false",
        "os_all": json.dumps(ALL_OS),
        "os_unix": json.dumps(UNIX_OS),
    }


def changed_files_from_pr_merge(cwd: str | None = None) -> list[str] | None:
    """Inspect HEAD^1..HEAD on a GitHub Actions PR merge commit; return None on any ambiguity."""
    verify = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", "HEAD^2"],
        cwd=cwd,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    if verify.returncode != 0:
        return None
    diff = subprocess.run(
        ["git", "diff", "-z", "--name-only", "HEAD^1", "HEAD"],
        cwd=cwd,
        capture_output=True,
        check=False,
    )
    if diff.returncode != 0:
        return None
    raw = diff.stdout.decode("utf-8", errors="surrogateescape")
    if not raw:
        return []
    return [entry for entry in raw.split("\0") if entry]


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--github-output", default=os.environ.get("GITHUB_OUTPUT", ""))
    args = parser.parse_args(argv)

    event_name = os.environ.get("GITHUB_EVENT_NAME", "")
    paths = changed_files_from_pr_merge() if event_name == "pull_request" else None
    outputs = compute_outputs(event_name, paths)

    if args.github_output:
        with open(args.github_output, "a", encoding="utf-8") as fh:
            for key, value in outputs.items():
                fh.write(f"{key}={value}\n")

    count = 0 if paths is None else len(paths)
    print(f"event={event_name or '<unset>'} changed_paths={count} docs_only={outputs['docs_only']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
