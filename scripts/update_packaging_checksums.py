#!/usr/bin/env python3
"""Update or verify pinned release version and SHA-256 checksums in ECO-5 packaging files."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_FORMULA = ROOT / "packaging" / "homebrew" / "Formula" / "oxideswarm.rb"
DEFAULT_DOCKERFILE = ROOT / "packaging" / "container" / "Dockerfile"

SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?$")

REQUIRED_TARGETS = {
    "mac_arm": "oxideswarm-{version}-aarch64-apple-darwin.tar.gz",
    "mac_intel": "oxideswarm-{version}-x86_64-apple-darwin.tar.gz",
    "linux_amd64": "oxideswarm-{version}-x86_64-unknown-linux-gnu.tar.gz",
    "linux_amd64_gpu": "oxideswarm-{version}-x86_64-unknown-linux-gnu-gpu.tar.gz",
}


def parse_sha256sums(sums_text: str, version: str) -> dict[str, str]:
    by_name: dict[str, str] = {}
    for line_no, raw in enumerate(sums_text.splitlines(), 1):
        line = raw.strip()
        if not line:
            continue
        parts = line.split()
        if len(parts) < 2:
            raise ValueError(f"SHA256SUMS line {line_no} is malformed: {raw!r}")
        digest = parts[0].lower()
        filename = parts[-1].lstrip("*")
        if not SHA256_RE.fullmatch(digest):
            raise ValueError(
                f"SHA256SUMS line {line_no} has invalid SHA-256 digest {parts[0]!r} for {filename!r}"
            )
        by_name[Path(filename).name] = digest

    resolved: dict[str, str] = {}
    for key, template in REQUIRED_TARGETS.items():
        archive = template.format(version=version)
        if archive not in by_name:
            raise ValueError(f"Missing expected archive {archive!r} in SHA256SUMS")
        resolved[key] = by_name[archive]
    return resolved


def _replace_once(pattern: re.Pattern[str], replacement: str, text: str, label: str) -> str:
    updated, count = pattern.subn(replacement, text, count=1)
    if count != 1:
        raise ValueError(f"Expected exactly 1 match for {label}, found {count}")
    return updated


def update_formula_text(text: str, version: str, sums: dict[str, str]) -> str:
    updated = _replace_once(
        re.compile(r'^(\s*version\s+")[^"]+(")', re.MULTILINE),
        rf"\g<1>{version}\g<2>",
        text,
        "Formula version",
    )
    updated = _replace_once(
        re.compile(
            r'(aarch64-apple-darwin\.tar\.gz"\n\s*sha256\s+")[0-9a-f]{64}(")',
            re.MULTILINE,
        ),
        rf"\g<1>{sums['mac_arm']}\g<2>",
        updated,
        "Formula aarch64-apple-darwin sha256",
    )
    updated = _replace_once(
        re.compile(
            r'(x86_64-apple-darwin\.tar\.gz"\n\s*sha256\s+")[0-9a-f]{64}(")',
            re.MULTILINE,
        ),
        rf"\g<1>{sums['mac_intel']}\g<2>",
        updated,
        "Formula x86_64-apple-darwin sha256",
    )
    updated = _replace_once(
        re.compile(
            r'(x86_64-unknown-linux-gnu\.tar\.gz"\n\s*sha256\s+")[0-9a-f]{64}(")',
            re.MULTILINE,
        ),
        rf"\g<1>{sums['linux_amd64']}\g<2>",
        updated,
        "Formula x86_64-unknown-linux-gnu sha256",
    )
    return updated


def update_dockerfile_text(text: str, version: str, sums: dict[str, str]) -> str:
    updated = _replace_once(
        re.compile(r"^(ARG\s+OXIDESWARM_VERSION=)[^\s]+", re.MULTILINE),
        rf"\g<1>{version}",
        text,
        "Dockerfile OXIDESWARM_VERSION",
    )
    updated = _replace_once(
        re.compile(r"^(ARG\s+OXIDESWARM_SHA256_LINUX_AMD64=)[0-9a-f]{64}", re.MULTILINE),
        rf"\g<1>{sums['linux_amd64']}",
        updated,
        "Dockerfile OXIDESWARM_SHA256_LINUX_AMD64",
    )
    updated = _replace_once(
        re.compile(r"^(ARG\s+OXIDESWARM_SHA256_LINUX_AMD64_GPU=)[0-9a-f]{64}", re.MULTILINE),
        rf"\g<1>{sums['linux_amd64_gpu']}",
        updated,
        "Dockerfile OXIDESWARM_SHA256_LINUX_AMD64_GPU",
    )
    return updated


def run(
    version: str,
    sums_path: Path,
    formula_path: Path,
    dockerfile_path: Path,
    check_only: bool,
) -> int:
    if not VERSION_RE.fullmatch(version):
        raise ValueError(f"Invalid version {version!r}")

    sums = parse_sha256sums(sums_path.read_text(encoding="utf-8"), version)
    formula_before = formula_path.read_text(encoding="utf-8")
    dockerfile_before = dockerfile_path.read_text(encoding="utf-8")

    formula_after = update_formula_text(formula_before, version, sums)
    dockerfile_after = update_dockerfile_text(dockerfile_before, version, sums)

    if check_only:
        drifts = []
        if formula_after != formula_before:
            drifts.append(str(formula_path))
        if dockerfile_after != dockerfile_before:
            drifts.append(str(dockerfile_path))
        if drifts:
            print(
                f"Packaging checksum drift detected in: {', '.join(drifts)}",
                file=sys.stderr,
            )
            return 1
        print(f"OK: {formula_path.name} and {dockerfile_path.name} match {version} SHA256SUMS")
        return 0

    formula_path.write_text(formula_after, encoding="utf-8", newline="\n")
    dockerfile_path.write_text(dockerfile_after, encoding="utf-8", newline="\n")
    print(f"Updated {formula_path} and {dockerfile_path} to {version}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Update or verify ECO-5 Homebrew formula and container Dockerfile release checksums."
    )
    parser.add_argument("--version", required=True, help="Release version without leading v (e.g. 0.4.6)")
    parser.add_argument("--sums", required=True, type=Path, help="Path to release SHA256SUMS file")
    parser.add_argument("--formula", type=Path, default=DEFAULT_FORMULA, help="Path to Formula/oxideswarm.rb")
    parser.add_argument("--dockerfile", type=Path, default=DEFAULT_DOCKERFILE, help="Path to container Dockerfile")
    parser.add_argument("--check", action="store_true", help="Exit non-zero if files differ from SHA256SUMS")
    args = parser.parse_args(argv)

    try:
        return run(args.version, args.sums, args.formula, args.dockerfile, args.check)
    except (OSError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
