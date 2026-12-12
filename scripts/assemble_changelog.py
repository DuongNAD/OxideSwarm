#!/usr/bin/env python3
"""Validate and assemble Keep a Changelog fragments from changelog.d/ into CHANGELOG.md."""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

IGNORED_NAMES = {"README.md", ".gitkeep"}
ALLOWED_FILENAME_RE = re.compile(r"^[a-z0-9][a-z0-9._-]*\.md$")
WIRE_HEADING_RE = re.compile(r"^Wire change \(protocol \d+\)$")
RELEASE_HEADER_RE = re.compile(r"^## \[([^\]]+)\](.*)$")
STANDARD_SECTIONS = (
    "Security",
    "Added",
    "Changed",
    "Deprecated",
    "Removed",
    "Fixed",
    "Tests and benchmarks",
    "Documentation",
)


class FragmentError(ValueError):
    """Raised when a fragment fails format or path validation."""


def is_valid_section_heading(heading: str) -> bool:
    """Return True if a level-3 heading is a supported Keep a Changelog section."""
    return bool(WIRE_HEADING_RE.match(heading) or heading in STANDARD_SECTIONS)


def section_sort_key(heading: str) -> tuple[int, int, str]:
    """Return deterministic ordering key placing Wire change before standard sections."""
    m = WIRE_HEADING_RE.match(heading)
    if m:
        proto_num = int(heading.rsplit("protocol ", 1)[1].rstrip(")"))
        return (0, proto_num, heading)
    return (1, STANDARD_SECTIONS.index(heading), heading)


def iter_fragment_files(fragments_dir: Path) -> list[Path]:
    """List sorted non-ignored files in changelog.d/, rejecting subdirectories or symlinks."""
    if not fragments_dir.exists():
        return []
    if not fragments_dir.is_dir() or fragments_dir.is_symlink():
        raise FragmentError(f"{fragments_dir}: must be a regular directory, not a symlink or file")

    files: list[Path] = []
    for entry in sorted(fragments_dir.iterdir(), key=lambda p: p.name):
        if entry.name in IGNORED_NAMES:
            if entry.is_symlink() or not entry.is_file():
                raise FragmentError(f"{entry}: ignored metadata entry must be a regular file")
            continue
        if entry.is_symlink():
            raise FragmentError(f"{entry}: symlinks are not allowed in changelog.d/")
        if entry.is_dir():
            raise FragmentError(f"{entry}: subdirectories are not allowed in changelog.d/")
        if not entry.is_file():
            raise FragmentError(f"{entry}: unsupported non-regular entry in changelog.d/")
        if not ALLOWED_FILENAME_RE.match(entry.name):
            raise FragmentError(
                f"{entry.name}: filename must match ^[a-z0-9][a-z0-9._-]*\\.md$"
            )
        files.append(entry)
    return files


def parse_fragment_text(raw: bytes, label: str) -> dict[str, list[str]]:
    """Validate raw bytes and return `{section_heading: [bullet_block, ...]}`."""
    if raw.startswith(b"\xef\xbb\xbf"):
        raise FragmentError(f"{label}: UTF-8 BOM is not allowed")
    if b"\r" in raw:
        raise FragmentError(f"{label}: CR/CRLF line endings are not allowed (use LF)")
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise FragmentError(f"{label}: invalid UTF-8 ({exc})") from exc

    if not text.strip():
        raise FragmentError(f"{label}: fragment is empty")

    sections: dict[str, list[str]] = {}
    current_heading: str | None = None
    current_bullet_lines: list[str] = []

    def flush_bullet() -> None:
        if current_bullet_lines:
            assert current_heading is not None
            sections.setdefault(current_heading, []).append("\n".join(current_bullet_lines))
            current_bullet_lines.clear()

    for lineno, line in enumerate(text.splitlines(), start=1):
        if not line.strip():
            continue
        if line.startswith("## "):
            raise FragmentError(
                f"{label}:{lineno}: level-2 release heading is not allowed in fragments"
            )
        if line.startswith("# "):
            raise FragmentError(
                f"{label}:{lineno}: level-1 heading is not allowed in fragments"
            )
        if line.startswith("### "):
            flush_bullet()
            heading = line[4:].strip()
            if not is_valid_section_heading(heading):
                raise FragmentError(
                    f"{label}:{lineno}: unknown section heading '### {heading}'"
                )
            current_heading = heading
            sections.setdefault(heading, [])
            continue
        if line.startswith("- "):
            if current_heading is None:
                raise FragmentError(
                    f"{label}:{lineno}: bullet before any '### <Section>' heading"
                )
            flush_bullet()
            current_bullet_lines.append(line.rstrip())
            continue
        if line.startswith("  ") and current_bullet_lines:
            current_bullet_lines.append(line.rstrip())
            continue
        raise FragmentError(
            f"{label}:{lineno}: expected '### <Section>' or '- <bullet>' (or two-space continuation)"
        )

    flush_bullet()

    non_empty_sections = {k: v for k, v in sections.items() if v}
    if not non_empty_sections:
        raise FragmentError(f"{label}: fragment contains no bullet items")
    for heading, bullets in sections.items():
        if not bullets:
            raise FragmentError(f"{label}: section '### {heading}' has no bullet items")
    return non_empty_sections


def load_fragments(fragments_dir: Path) -> tuple[list[Path], dict[str, list[str]]]:
    """Validate and collect sections from all fragments in deterministic filename order."""
    files = iter_fragment_files(fragments_dir)
    merged: dict[str, list[str]] = {}
    for fp in files:
        parsed = parse_fragment_text(fp.read_bytes(), fp.name)
        for heading, bullets in parsed.items():
            merged.setdefault(heading, []).extend(bullets)
    return files, merged


def parse_section_map(block: str) -> tuple[list[str], dict[str, list[str]]]:
    """Split a release body into leading prose paragraphs and `{heading: [raw_lines]}`."""
    preamble: list[str] = []
    sections: dict[str, list[str]] = {}
    current_heading: str | None = None
    in_preamble = True
    for line in block.splitlines():
        if line.startswith("### "):
            in_preamble = False
            current_heading = line[4:].strip()
            sections.setdefault(current_heading, [])
            continue
        if in_preamble:
            preamble.append(line)
        else:
            assert current_heading is not None
            if line.strip() or (sections[current_heading] and sections[current_heading][-1] != ""):
                sections[current_heading].append(line)
    while preamble and not preamble[0].strip():
        preamble.pop(0)
    while preamble and not preamble[-1].strip():
        preamble.pop()
    for heading in list(sections.keys()):
        while sections[heading] and not sections[heading][-1].strip():
            sections[heading].pop()
        if not sections[heading]:
            del sections[heading]
    return preamble, sections


def format_sections(merged: dict[str, list[str]]) -> str:
    """Render `{heading: [item_or_line, ...]}` in canonical Keep a Changelog order."""
    if not merged:
        return ""
    ordered = sorted(merged.keys(), key=section_sort_key)
    parts: list[str] = []
    for heading in ordered:
        lines = [f"### {heading}"]
        lines.extend(merged[heading])
        parts.append("\n".join(lines))
    return "\n\n".join(parts) + "\n"


def assemble_changelog_text(
    changelog_text: str,
    fragments_by_section: dict[str, list[str]],
    *,
    version: str | None = None,
    release_date: str | None = None,
    unreleased: bool = False,
) -> str:
    """Assemble fragment entries into CHANGELOG.md text without altering older releases."""
    if not unreleased and (not version or not release_date):
        raise ValueError("Specify either --unreleased or both --version and --date")

    m_unrel = re.search(r"(?m)^## \[Unreleased\]\n", changelog_text)
    if not m_unrel:
        raise ValueError("CHANGELOG.md is missing a '## [Unreleased]' header")

    prefix = changelog_text[: m_unrel.start()]
    after_unrel_hdr = changelog_text[m_unrel.end() :]
    m_next = re.search(r"(?m)^## \[", after_unrel_hdr)
    if m_next:
        unrel_body = after_unrel_hdr[: m_next.start()]
        rest_releases = after_unrel_hdr[m_next.start() :]
    else:
        unrel_body = after_unrel_hdr
        rest_releases = ""

    preamble, existing_sections = parse_section_map(unrel_body)
    combined: dict[str, list[str]] = {k: list(v) for k, v in existing_sections.items()}
    for heading, bullets in fragments_by_section.items():
        combined.setdefault(heading, []).extend(bullets)

    rendered_body = ""
    if preamble:
        rendered_body += "\n".join(preamble) + "\n"
        if combined:
            rendered_body += "\n"
    if combined:
        rendered_body += format_sections(combined)

    if unreleased:
        if rendered_body:
            new_top = f"## [Unreleased]\n\n{rendered_body}"
        else:
            new_top = "## [Unreleased]\n"
        if rest_releases:
            if not new_top.endswith("\n\n"):
                new_top = new_top.rstrip("\n") + "\n\n"
            return prefix + new_top + rest_releases
        return prefix + new_top

    assert version is not None and release_date is not None
    if rendered_body:
        release_block = f"## [{version}] - {release_date}\n\n{rendered_body}"
    else:
        release_block = f"## [{version}] - {release_date}\n"
    if rest_releases and not release_block.endswith("\n\n"):
        release_block = release_block.rstrip("\n") + "\n\n"
    return f"{prefix}## [Unreleased]\n\n{release_block}{rest_releases}"


def main(argv: list[str] | None = None) -> int:
    """CLI entrypoint."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--fragments-dir",
        type=Path,
        default=Path("changelog.d"),
        help="Directory holding fragment files (default: changelog.d)",
    )
    parser.add_argument(
        "--changelog",
        type=Path,
        default=Path("CHANGELOG.md"),
        help="Path to CHANGELOG.md (default: CHANGELOG.md)",
    )
    parser.add_argument("--check", action="store_true", help="Validate all fragments and exit")
    parser.add_argument("--preview", action="store_true", help="Print assembled sections to stdout")
    parser.add_argument("--unreleased", action="store_true", help="Assemble into ## [Unreleased]")
    parser.add_argument("--version", help="Target release version header (e.g. 0.4.8)")
    parser.add_argument("--date", help="Release date YYYY-MM-DD for --version")
    mode_group = parser.add_mutually_exclusive_group()
    mode_group.add_argument("--dry-run", action="store_true", help="Print result without modifying files")
    mode_group.add_argument("--apply", action="store_true", help="Write CHANGELOG.md and prune consumed fragments")
    parser.add_argument(
        "--keep-fragments",
        action="store_true",
        help="Keep fragment files after --apply (default deletes consumed fragments when cutting a version)",
    )
    args = parser.parse_args(argv)

    try:
        files, merged = load_fragments(args.fragments_dir)
    except FragmentError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    if args.check:
        print(f"OK: validated {len(files)} fragment(s) in {args.fragments_dir}")
        return 0

    if args.preview:
        sys.stdout.write(format_sections(merged))
        return 0

    if not args.unreleased and not (args.version and args.date):
        parser.error("Choose --check, --preview, --unreleased, or --version <X.Y.Z> --date <YYYY-MM-DD>")
    if not args.dry_run and not args.apply:
        parser.error("Assembly mode requires either --dry-run or --apply")

    changelog_raw = args.changelog.read_bytes()
    if b"\r" in changelog_raw:
        print(f"ERROR: {args.changelog} contains CR/CRLF endings", file=sys.stderr)
        return 1
    updated = assemble_changelog_text(
        changelog_raw.decode("utf-8"),
        merged,
        version=args.version,
        release_date=args.date,
        unreleased=args.unreleased,
    )

    if args.dry_run:
        sys.stdout.write(updated)
        return 0

    with args.changelog.open("w", encoding="utf-8", newline="\n") as fh:
        fh.write(updated)

    removed = 0
    if not args.keep_fragments and not args.unreleased:
        for fp in files:
            fp.unlink()
            removed += 1

    print(
        f"OK: updated {args.changelog} from {len(files)} fragment(s) (removed {removed} fragment(s))"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
