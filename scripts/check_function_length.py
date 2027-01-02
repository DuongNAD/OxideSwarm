#!/usr/bin/env python3
"""Rust function length guard (design 0125, MAINT-3).

Runs `cargo clippy --workspace --lib --bins --locked --message-format=json -- -W clippy::too_many_lines`
(using `clippy.toml` `too-many-lines-threshold = 200`), parses `clippy::too_many_lines` diagnostics,
and compares them against `scripts/rust-function-length-allowlist.txt` (modeled on
`crates/cli/src/size_check.rs`).

Rules:
- An unlisted function over 200 lines fails.
- A listed function over its allowlisted line count fails.
- A listed function that shrank (or dropped to <= 200 lines / disappeared) prints a warning.
- The allowlist is shrink-only against a baseline: adding a new key or raising a number fails.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from typing import Dict, List, Mapping, NamedTuple, Optional, Tuple, Union

MAX_FUNCTION_LINES = 200
DEFAULT_ALLOWLIST = "scripts/rust-function-length-allowlist.txt"
CURRENT_ALLOWLIST_VERSION = 2
VALID_PLATFORM_SCOPES = ("windows", "unix", "linux", "macos")
_ALLOWLIST_VERSION_RE = re.compile(r"^#\s*allowlist-version\s*:\s*(\d+)\s*$")

ALLOWLIST_HEADER = """\
# Rust functions allowed to exceed 200 lines (design 0125, MAINT-3).
# allowlist-version: 2
#
# Format: <path>::[Type::]<fn_name> <max_lines> [windows|unix|linux|macos[,...]], one per line
# (`#` starts a comment). Omit the platform tag for cross-platform functions.
# Duplicate keys inside the same file (if any) are suffixed with `#2`, `#3`, ... in source order.
# Enforced by `python3 scripts/check_function_length.py` using `clippy.toml`
# (`too-many-lines-threshold = 200`) and `cargo clippy --workspace --lib --bins --locked
# --message-format=json -- -W clippy::too_many_lines`:
#   - a function not listed here fails when Clippy reports more than 200 lines;
#   - a listed function fails when it exceeds its allowlisted maximum;
#   - a platform-scoped entry (such as `windows` or `windows,macos`) is enforced on matching
#     platforms, skipped (without spurious warnings) on non-matching platforms, and fails if
#     compiled on a non-matching platform;
#   - the list may only shrink: never add an entry, widen a platform scope, or raise a number;
#   - a listed function that shrank only gets a warning: lower its maximum, or delete the
#     entry once the function is at or below 200 lines.
"""


class AllowlistEntry(NamedTuple):
    max_lines: int
    platform: Optional[str] = None


def detect_platform(override: Optional[str] = None) -> str:
    """Normalizes the active OS platform to `windows`, `linux`, or `macos`."""
    if override and override != "auto":
        if override not in ("windows", "linux", "macos"):
            raise ValueError(f"unsupported platform override: {override}")
        return override
    if sys.platform.startswith("win"):
        return "windows"
    if sys.platform == "darwin":
        return "macos"
    return "linux"


ALL_PLATFORMS = frozenset(("windows", "linux", "macos"))


def parse_platform_scope(raw: str) -> str:
    """Validates a platform tag or comma-separated list (e.g. `windows`, `windows,macos`)."""
    tokens = [tok.strip().lower() for tok in raw.split(",")]
    if not tokens or any(not tok for tok in tokens):
        raise ValueError(
            f"malformed platform scope `{raw}` "
            f"(expected comma-separated subset of {', '.join(VALID_PLATFORM_SCOPES)})"
        )
    seen = set()
    expanded = set()
    for tok in tokens:
        if tok not in VALID_PLATFORM_SCOPES:
            raise ValueError(
                f"unknown platform scope `{tok}` in `{raw}` "
                f"(expected one of {', '.join(VALID_PLATFORM_SCOPES)})"
            )
        if tok in seen:
            raise ValueError(f"duplicate platform token `{tok}` in `{raw}`")
        seen.add(tok)
        if tok == "unix":
            expanded.update(("linux", "macos"))
        else:
            expanded.add(tok)
    if expanded == ALL_PLATFORMS:
        raise ValueError(
            f"platform scope `{raw}` covers all platforms; omit the platform tag instead"
        )
    return ",".join(tokens)


def scope_platforms(scope: Optional[str]) -> frozenset[str]:
    """Expands an optional platform scope string into the concrete OS set it covers."""
    if scope is None:
        return ALL_PLATFORMS
    out = set()
    for tok in scope.split(","):
        t = tok.strip().lower()
        if t == "unix":
            out.update(("linux", "macos"))
        else:
            out.add(t)
    return frozenset(out)


def platform_matches(scope: Optional[str], current_platform: str) -> bool:
    """Returns True when an allowlist platform scope applies to `current_platform`."""
    return current_platform in scope_platforms(scope)

_LINE_COUNT_RE = re.compile(r"\((\d+)/(\d+)\)")
_FN_NAME_RE = re.compile(r"\bfn\s+([A-Za-z_][A-Za-z0-9_]*)")
_IMPL_HEADER_RE = re.compile(r"^(?:unsafe\s+)?impl(?:\s*<[^>]*>)?\s+(.+)$")


def _extract_impl_type(header_line: str) -> Optional[str]:
    """Extracts the implementing type name from a top-level rustfmt'd `impl` line."""
    m = _IMPL_HEADER_RE.match(header_line.strip())
    if not m:
        return None
    rest = m.group(1).split("{", 1)[0].split(" where ", 1)[0].strip()
    if " for " in rest:
        rest = rest.split(" for ", 1)[1].strip()
    # Strip generic parameters / lifetimes / references so keys stay readable and stable.
    rest = re.sub(r"<.*>", "", rest).strip()
    rest = rest.lstrip("&").strip()
    if not rest:
        return None
    # Keep the final path segment (e.g., `crate::Foo` -> `Foo`).
    ident = rest.split("::")[-1].strip()
    if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", ident):
        return ident
    return None


def _find_enclosing_impl_type(src_lines: List[str], line_start: int) -> Optional[str]:
    """Finds the enclosing top-level `impl` type for a 1-based line inside `src_lines`."""
    idx = min(max(0, line_start - 1), len(src_lines) - 1)
    for i in range(idx, -1, -1):
        raw = src_lines[i]
        if raw.startswith("}"):
            return None
        if raw.startswith("impl") or raw.startswith("unsafe impl"):
            # Skip single-line impl blocks that close on the same line.
            if "{" in raw and raw.rstrip().endswith("}"):
                continue
            return _extract_impl_type(raw)
    return None


def _identify_function(
    rel_path: str,
    line_start: int,
    span_text: List[dict],
    root: Path,
) -> str:
    """Builds `<rel_path>::[Type::]<fn_name>` from source file or Clippy span text."""
    fn_name: Optional[str] = None
    impl_type: Optional[str] = None

    src_path = root / rel_path
    if src_path.is_file():
        try:
            src_lines = src_path.read_text(encoding="utf-8").splitlines()
        except OSError:
            src_lines = []
        if src_lines and line_start >= 1:
            window = "\n".join(
                src_lines[max(0, line_start - 1) : min(len(src_lines), line_start + 8)]
            )
            fm = _FN_NAME_RE.search(window)
            if fm:
                fn_name = fm.group(1)
            if line_start <= len(src_lines) and src_lines[line_start - 1].startswith(
                (" ", "\t")
            ):
                impl_type = _find_enclosing_impl_type(src_lines, line_start)

    if fn_name is None and span_text:
        joined = "\n".join(entry.get("text", "") for entry in span_text)
        fm = _FN_NAME_RE.search(joined)
        if fm:
            fn_name = fm.group(1)

    if fn_name is None:
        fn_name = f"unknown@{line_start}"

    if impl_type:
        return f"{rel_path}::{impl_type}::{fn_name}"
    return f"{rel_path}::{fn_name}"


def parse_clippy_json(text: str, root: Optional[Path] = None) -> List[Tuple[str, int]]:
    """Parses JSON-lines output from `cargo clippy --message-format=json`.

    Returns sorted `(key, line_count)` pairs for `clippy::too_many_lines` diagnostics.
    """
    base_root = root if root is not None else Path.cwd()
    raw_items: List[Tuple[str, int, int]] = []
    seen_spans = set()

    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid JSON line from clippy: {exc}: {line[:120]}") from exc
        if obj.get("reason") != "compiler-message":
            continue
        msg = obj.get("message") or {}
        code_obj = msg.get("code") or {}
        if code_obj.get("code") != "clippy::too_many_lines":
            continue
        spans = msg.get("spans") or []
        primary = [s for s in spans if s.get("is_primary")]
        span = primary[0] if primary else (spans[0] if spans else {})
        rel_path = (span.get("file_name") or "").replace("\\", "/")
        if not rel_path:
            raise ValueError(f"clippy::too_many_lines diagnostic missing file_name: {msg}")
        line_start = int(span.get("line_start") or 0)
        count_match = _LINE_COUNT_RE.search(msg.get("message") or "")
        if not count_match:
            raise ValueError(
                f"clippy::too_many_lines diagnostic missing `(N/M)` count: {msg.get('message')}"
            )
        line_count = int(count_match.group(1))
        span_key = (rel_path, line_start, line_count)
        if span_key in seen_spans:
            continue
        seen_spans.add(span_key)
        fn_key = _identify_function(rel_path, line_start, span.get("text") or [], base_root)
        raw_items.append((fn_key, line_start, line_count))

    # Disambiguate any remaining identical keys deterministically in source order.
    raw_items.sort(key=lambda item: (item[0], item[1]))
    totals: Dict[str, int] = {}
    for fn_key, _, _ in raw_items:
        totals[fn_key] = totals.get(fn_key, 0) + 1

    occurrences: Dict[str, int] = {}
    resolved: List[Tuple[str, int]] = []
    for fn_key, _, line_count in raw_items:
        if totals[fn_key] == 1:
            resolved.append((fn_key, line_count))
        else:
            idx = occurrences.get(fn_key, 0) + 1
            occurrences[fn_key] = idx
            resolved.append((fn_key if idx == 1 else f"{fn_key}#{idx}", line_count))

    resolved.sort(key=lambda item: item[0])
    return resolved


def parse_allowlist_entries(
    text: str, allowlist_label: str = DEFAULT_ALLOWLIST
) -> Tuple[Dict[str, AllowlistEntry], int]:
    """Parses `<key> <max_lines> [platform]` lines and optional `# allowlist-version: N` header.

    Returns `(entries, version)` where `version` defaults to `1` if the header has no version tag.
    """
    mapping: Dict[str, AllowlistEntry] = {}
    version = 1
    for lineno, raw in enumerate(text.splitlines(), start=1):
        vm = _ALLOWLIST_VERSION_RE.match(raw.strip())
        if vm:
            parsed_ver = int(vm.group(1))
            if parsed_ver < 1 or parsed_ver > CURRENT_ALLOWLIST_VERSION:
                raise ValueError(
                    f"{allowlist_label}:{lineno}: unsupported allowlist-version {parsed_ver}"
                )
            version = max(version, parsed_ver)
            continue
        # Preserve `#2` suffix in keys by only treating `#` as comment when preceded by
        # start-of-line or whitespace.
        cleaned = re.split(r"(?:^|\s)#", raw, maxsplit=1)[0].strip()
        if not cleaned:
            continue
        parts = cleaned.split()
        if len(parts) not in (2, 3) or not parts[1].isdigit():
            raise ValueError(
                f"{allowlist_label}:{lineno}: expected `<key> <max_lines> [platform]`, got `{raw}`"
            )
        key, max_lines = parts[0], int(parts[1])
        platform: Optional[str] = None
        if len(parts) == 3:
            try:
                platform = parse_platform_scope(parts[2])
            except ValueError as exc:
                raise ValueError(f"{allowlist_label}:{lineno}: {exc}") from exc
        if max_lines <= MAX_FUNCTION_LINES:
            raise ValueError(
                f"{allowlist_label}:{lineno}: `{key}` has maximum {max_lines}, which is not "
                f"above the limit {MAX_FUNCTION_LINES}; remove the entry"
            )
        if key in mapping:
            raise ValueError(f"{allowlist_label}:{lineno}: duplicate entry `{key}`")
        mapping[key] = AllowlistEntry(max_lines=max_lines, platform=platform)
    return mapping, version


def parse_allowlist(text: str, allowlist_label: str = DEFAULT_ALLOWLIST) -> Dict[str, int]:
    """Parses allowlist text and returns `{key: max_lines}` (compatibility helper)."""
    entries, _ = parse_allowlist_entries(text, allowlist_label)
    return {key: entry.max_lines for key, entry in entries.items()}


def _coerce_entries(
    raw: Mapping[str, Union[AllowlistEntry, int]],
) -> Dict[str, AllowlistEntry]:
    out: Dict[str, AllowlistEntry] = {}
    for key, val in raw.items():
        if isinstance(val, AllowlistEntry):
            out[key] = val
        else:
            out[key] = AllowlistEntry(max_lines=int(val), platform=None)
    return out


def evaluate(
    measured: List[Tuple[str, int]],
    allowlist: Mapping[str, Union[AllowlistEntry, int]],
    base_allowlist: Optional[Mapping[str, Union[AllowlistEntry, int]]] = None,
    *,
    platform: Optional[str] = None,
    allowlist_version: int = CURRENT_ALLOWLIST_VERSION,
    base_version: int = CURRENT_ALLOWLIST_VERSION,
) -> Tuple[List[str], List[str]]:
    """Compares measured `(key, lines)` against allowlist and optional shrink-only baseline."""
    current_platform = detect_platform(platform)
    entries = _coerce_entries(allowlist)
    base_entries = _coerce_entries(base_allowlist) if base_allowlist is not None else None

    failures: List[str] = []
    warnings: List[str] = []
    measured_map: Dict[str, int] = {}

    for key, lines in measured:
        measured_map[key] = lines
        entry = entries.get(key)
        if entry is None:
            if lines > MAX_FUNCTION_LINES:
                failures.append(
                    f"{key}: has {lines} lines, above the limit {MAX_FUNCTION_LINES}; "
                    f"split the function (do not add it to the allowlist)"
                )
        else:
            if not platform_matches(entry.platform, current_platform):
                failures.append(
                    f"{key}: marked `{entry.platform}`-only in allowlist but compiled on "
                    f"`{current_platform}`; remove the platform tag or fix cfg gating"
                )
            if lines > entry.max_lines:
                failures.append(
                    f"{key}: has {lines} lines, above its allowlisted maximum {entry.max_lines}; "
                    f"the allowlist may only shrink"
                )
            elif lines < entry.max_lines:
                if lines > MAX_FUNCTION_LINES:
                    warnings.append(
                        f"{key}: now {lines} lines, lower its allowlist maximum from "
                        f"{entry.max_lines} to {lines}"
                    )
                else:
                    warnings.append(
                        f"{key}: now {lines} lines, at or below {MAX_FUNCTION_LINES}; "
                        f"remove its allowlist entry (was {entry.max_lines})"
                    )

    for key in sorted(entries):
        entry = entries[key]
        if key not in measured_map and platform_matches(entry.platform, current_platform):
            warnings.append(
                f"{key}: allowlisted (max {entry.max_lines}) but no longer exceeds "
                f"{MAX_FUNCTION_LINES} lines (or was removed); remove its allowlist entry"
            )

    if base_entries is not None:
        if allowlist_version < base_version:
            failures.append(
                f"allowlist version downgraded from {base_version} to {allowlist_version}; "
                f"the allowlist may only move forward"
            )
        non_linux_seed_migration = base_version == 1 and allowlist_version >= 2
        for key, entry in sorted(entries.items()):
            base_entry = base_entries.get(key)
            if base_entry is None:
                if (
                    non_linux_seed_migration
                    and entry.platform is not None
                    and not platform_matches(entry.platform, "linux")
                ):
                    continue
                failures.append(
                    f"{key}: added to allowlist (max {entry.max_lines}); "
                    f"the allowlist may only shrink"
                )
            else:
                if entry.max_lines > base_entry.max_lines:
                    failures.append(
                        f"{key}: allowlist maximum raised from {base_entry.max_lines} to "
                        f"{entry.max_lines}; the allowlist may only shrink"
                    )
                if scope_platforms(entry.platform) != scope_platforms(base_entry.platform):
                    failures.append(
                        f"{key}: platform scope changed from `{base_entry.platform or 'all'}` "
                        f"to `{entry.platform or 'all'}`; platform scope cannot be altered"
                    )

    return failures, warnings


def format_allowlist(
    measured: List[Tuple[str, int]],
    existing_entries: Optional[Mapping[str, AllowlistEntry]] = None,
    platform: Optional[str] = None,
) -> str:
    """Formats measured `(key, lines)` pairs into canonical allowlist text.

    Preserves platform-scoped entries from `existing_entries` that belong to other platforms so
    regenerating on Linux does not drop `windows` entries (and vice versa).
    """
    current_platform = detect_platform(platform)
    merged: Dict[str, AllowlistEntry] = {}
    if existing_entries:
        for key, entry in existing_entries.items():
            if not platform_matches(entry.platform, current_platform):
                merged[key] = entry
    for key, count in measured:
        if count > MAX_FUNCTION_LINES:
            prev_plat = existing_entries[key].platform if existing_entries and key in existing_entries else None
            merged[key] = AllowlistEntry(max_lines=count, platform=prev_plat)

    lines = [ALLOWLIST_HEADER.rstrip("\n"), ""]
    for key in sorted(merged):
        entry = merged[key]
        if entry.platform:
            lines.append(f"{key} {entry.max_lines} {entry.platform}")
        else:
            lines.append(f"{key} {entry.max_lines}")
    return "\n".join(lines) + "\n"


def _git_ref_exists(ref: str, root: Path) -> bool:
    res = subprocess.run(
        ["git", "rev-parse", "--verify", "--quiet", f"{ref}^{{commit}}"],
        cwd=root,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    return res.returncode == 0


def _git_show_file(ref: str, rel_path: str, root: Path) -> Optional[str]:
    res = subprocess.run(
        ["git", "show", f"{ref}:{rel_path}"],
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if res.returncode == 0:
        return res.stdout
    return None


def resolve_base_allowlist(
    allowlist_rel: str,
    current_text: str,
    root: Path,
    base_allowlist_path: Optional[str],
    base_ref: Optional[str],
    no_baseline: bool,
) -> Tuple[Optional[Dict[str, AllowlistEntry]], int, str]:
    """Resolves the shrink-only baseline allowlist according to CLI options."""
    if no_baseline:
        return None, CURRENT_ALLOWLIST_VERSION, "disabled"

    if base_allowlist_path is not None:
        text = Path(base_allowlist_path).read_text(encoding="utf-8")
        entries, ver = parse_allowlist_entries(text, base_allowlist_path)
        return entries, ver, base_allowlist_path

    if base_ref is not None:
        if not _git_ref_exists(base_ref, root):
            raise RuntimeError(f"baseline git ref not found: {base_ref}")
        text = _git_show_file(base_ref, allowlist_rel, root)
        if text is None:
            return None, CURRENT_ALLOWLIST_VERSION, f"{base_ref} (no allowlist yet)"
        entries, ver = parse_allowlist_entries(text, f"{base_ref}:{allowlist_rel}")
        return entries, ver, f"{base_ref}:{allowlist_rel}"

    # Default local behavior: compare against HEAD when the allowlist is edited locally,
    # otherwise against origin/master if it carries an allowlist.
    head_text = _git_show_file("HEAD", allowlist_rel, root)
    if head_text is not None and head_text != current_text:
        entries, ver = parse_allowlist_entries(head_text, f"HEAD:{allowlist_rel}")
        return entries, ver, f"HEAD:{allowlist_rel}"

    if _git_ref_exists("origin/master", root):
        master_text = _git_show_file("origin/master", allowlist_rel, root)
        if master_text is not None:
            entries, ver = parse_allowlist_entries(master_text, f"origin/master:{allowlist_rel}")
            return entries, ver, f"origin/master:{allowlist_rel}"

    return None, CURRENT_ALLOWLIST_VERSION, "none (initial allowlist)"


def run_clippy_json(root: Path) -> str:
    """Runs `cargo clippy` in JSON mode and returns stdout; raises on non-zero exit."""
    cmd = [
        "cargo",
        "clippy",
        "--workspace",
        "--lib",
        "--bins",
        "--locked",
        "--message-format=json",
        "--",
        "-W",
        "clippy::too_many_lines",
    ]
    res = subprocess.run(
        cmd,
        cwd=root,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if res.returncode != 0:
        detail = res.stderr.strip()[-2000:]
        raise RuntimeError(
            f"cargo clippy exited with code {res.returncode}:\n{detail}"
        )
    return res.stdout


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Enforce 200-line Rust function length guard.")
    parser.add_argument(
        "--allowlist",
        default=DEFAULT_ALLOWLIST,
        help=f"Path to allowlist relative to repo root (default: {DEFAULT_ALLOWLIST})",
    )
    parser.add_argument(
        "--clippy-json",
        help="Read Clippy JSON-lines output from this file instead of invoking cargo clippy",
    )
    parser.add_argument(
        "--base-allowlist",
        help="Compare allowlist monotonicity against this baseline allowlist file",
    )
    parser.add_argument(
        "--base-ref",
        help="Compare allowlist monotonicity against <git-ref>:<allowlist>",
    )
    parser.add_argument(
        "--no-baseline",
        action="store_true",
        help="Skip baseline monotonicity comparison",
    )
    parser.add_argument(
        "--generate",
        action="store_true",
        help="Write the current >200-line functions into the allowlist file",
    )
    parser.add_argument(
        "--platform",
        default="auto",
        choices=("auto", "windows", "linux", "macos"),
        help="Target platform for scoped allowlist entries (default: auto-detect host OS)",
    )
    parser.add_argument(
        "--root",
        default=".",
        help="Repository root directory (default: .)",
    )
    args = parser.parse_args(argv)

    root = Path(args.root).resolve()
    allowlist_rel = args.allowlist.replace("\\", "/")
    allowlist_path = Path(allowlist_rel) if os.path.isabs(allowlist_rel) else (root / allowlist_rel)

    try:
        current_platform = detect_platform(args.platform)
        if args.clippy_json:
            clippy_out = Path(args.clippy_json).read_text(encoding="utf-8")
        else:
            clippy_out = run_clippy_json(root)
        measured = parse_clippy_json(clippy_out, root=root)
    except (OSError, ValueError, RuntimeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    if args.generate:
        existing_entries = None
        if allowlist_path.is_file():
            try:
                existing_entries, _ = parse_allowlist_entries(
                    allowlist_path.read_text(encoding="utf-8"), allowlist_rel
                )
            except (OSError, ValueError):
                existing_entries = None
        content = format_allowlist(measured, existing_entries, platform=current_platform)
        allowlist_path.write_text(content, encoding="utf-8", newline="\n")
        count = sum(1 for _, lines in measured if lines > MAX_FUNCTION_LINES)
        print(f"Wrote {count} entries to {allowlist_path} (platform: {current_platform})")
        return 0

    try:
        current_text = allowlist_path.read_text(encoding="utf-8")
        allowlist, allowlist_version = parse_allowlist_entries(current_text, allowlist_rel)
        base_allowlist, base_version, base_label = resolve_base_allowlist(
            allowlist_rel,
            current_text,
            root,
            args.base_allowlist,
            args.base_ref,
            args.no_baseline,
        )
    except (OSError, ValueError, RuntimeError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    failures, warnings = evaluate(
        measured,
        allowlist,
        base_allowlist,
        platform=current_platform,
        allowlist_version=allowlist_version,
        base_version=base_version,
    )

    for w in warnings:
        print(f"warning: {w}")
    for f in failures:
        print(f"error: {f}", file=sys.stderr)

    print(
        f"function-length check ({current_platform}): {len(measured)} >{MAX_FUNCTION_LINES}-line "
        f"function(s) reported, {len(allowlist)} allowlisted (baseline: {base_label}), "
        f"{len(warnings)} warning(s), {len(failures)} error(s)."
    )
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main())
