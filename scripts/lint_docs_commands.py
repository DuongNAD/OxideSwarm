#!/usr/bin/env python3
"""Lint `oxideswarm` CLI commands in Markdown documentation against live `--help` output.

Stdlib-only (Python 3.9+). Discovers the full subcommand and option tree from
`<bin> [subcommand...] --help`, extracts runnable `oxideswarm` commands from
fenced shell code blocks in `README.md` and `docs/guides/*.md` (or `--files`),
and reports unknown subcommands or flags before `--`.

Exit codes:
  0  No unknown subcommands or flags found.
  1  One or more unknown subcommands or flags found.
  2  CLI usage or binary invocation error.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import Callable, Dict, Iterable, List, Optional, Sequence, Set, Tuple

SHELL_FENCE_LANGS: Set[str] = {
    "",
    "bash",
    "bat",
    "cmd",
    "console",
    "dos",
    "powershell",
    "ps",
    "ps1",
    "pwsh",
    "sh",
    "shell",
    "zsh",
}

BINARY_BASENAMES: Set[str] = {
    "oxideswarm",
    "oxideswarm.exe",
    "rusty-grid",
    "rusty-grid.exe",
}

OPTION_LINE_RE = re.compile(
    r"^\s{2,}(?:(-[A-Za-z]),\s+)?(--[a-z0-9][a-z0-9-]*|-[A-Za-z])(?:(?:\s+|=)(<[^>]+>|\[[^\]]+\]))?"
)
ALIAS_BLOCK_RE = re.compile(r"\[(?:alias|aliases):\s*([^\]]+)\]")
FLAG_TOKEN_RE = re.compile(r"--[a-z0-9][a-z0-9-]*|-[A-Za-z]")
COMMAND_LINE_RE = re.compile(r"^\s{2}([a-z0-9][a-z0-9-]*)(?:\s{2,}|\s*$)")
ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=.*$")


@dataclass
class CommandSpec:
    path: Tuple[str, ...]
    subcommands: Dict[str, "CommandSpec"] = field(default_factory=dict)
    flags: Set[str] = field(default_factory=set)
    value_flags: Set[str] = field(default_factory=set)
    requires_subcommand: bool = False


@dataclass
class CommandInvocation:
    file: str
    line: int
    raw: str
    tokens: List[str]


@dataclass
class LintFinding:
    file: str
    line: int
    kind: str  # "unknown-subcommand" | "unknown-flag"
    subcommand: str
    token: str
    snippet: str

    def to_dict(self) -> Dict[str, object]:
        return {
            "file": self.file,
            "line": self.line,
            "kind": self.kind,
            "subcommand": self.subcommand,
            "token": self.token,
            "snippet": self.snippet,
        }


def parse_help_text(path: Tuple[str, ...], text: str) -> Tuple[CommandSpec, List[str]]:
    """Parse clap `--help` output into a CommandSpec and direct child subcommand names."""
    spec = CommandSpec(path=path)
    children: List[str] = []
    section: Optional[str] = None
    last_option_takes_value = False

    for raw_line in text.splitlines():
        stripped = raw_line.strip()

        if raw_line.startswith("Usage:"):
            if "<COMMAND>" in raw_line:
                spec.requires_subcommand = True
            section = None
            continue

        if raw_line in ("Commands:", "Subcommands:"):
            section = "commands"
            continue
        if raw_line in ("Options:", "Flags:"):
            section = "options"
            last_option_takes_value = False
            continue
        if raw_line.endswith(":") and not raw_line.startswith(" "):
            section = None
            continue

        if section == "commands":
            m = COMMAND_LINE_RE.match(raw_line)
            if m:
                sub = m.group(1)
                if sub != "help" and sub not in children:
                    children.append(sub)
        elif section == "options":
            m = OPTION_LINE_RE.match(raw_line)
            if m:
                short_flag, main_flag, value_hint = m.group(1), m.group(2), m.group(3)
                takes_val = value_hint is not None
                last_option_takes_value = takes_val
                if short_flag:
                    spec.flags.add(short_flag)
                    if takes_val:
                        spec.value_flags.add(short_flag)
                if main_flag:
                    spec.flags.add(main_flag)
                    if takes_val:
                        spec.value_flags.add(main_flag)
                # Also capture any inline [alias: ...] on the same line
                for am in ALIAS_BLOCK_RE.finditer(raw_line):
                    for alias_tok in FLAG_TOKEN_RE.findall(am.group(1)):
                        spec.flags.add(alias_tok)
                        if takes_val:
                            spec.value_flags.add(alias_tok)
            elif stripped:
                # Continuation description line for previous option: look for [alias: ...]
                for am in ALIAS_BLOCK_RE.finditer(raw_line):
                    for alias_tok in FLAG_TOKEN_RE.findall(am.group(1)):
                        spec.flags.add(alias_tok)
                        if last_option_takes_value:
                            spec.value_flags.add(alias_tok)

    return spec, children


def discover_cli_schema(
    help_runner: Callable[[Tuple[str, ...]], str],
    root_path: Tuple[str, ...] = (),
    max_depth: int = 4,
) -> CommandSpec:
    """Recursively discover the CLI subcommand tree and options via `help_runner`."""
    text = help_runner(root_path)
    spec, children = parse_help_text(root_path, text)
    if len(root_path) < max_depth:
        for child in children:
            child_path = root_path + (child,)
            spec.subcommands[child] = discover_cli_schema(
                help_runner, child_path, max_depth=max_depth
            )
    return spec


def make_subprocess_help_runner(bin_path: str, timeout_s: float = 10.0) -> Callable[[Tuple[str, ...]], str]:
    def _run(cmd_path: Tuple[str, ...]) -> str:
        argv = [bin_path, *cmd_path, "--help"]
        proc = subprocess.run(
            argv,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout_s,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"command {' '.join(argv)!r} exited {proc.returncode}: {proc.stderr.strip()}"
            )
        return proc.stdout

    return _run


def _strip_prompt(line: str) -> str:
    s = line.lstrip()
    for prefix in ("PS> ", "$ ", "> "):
        if s.startswith(prefix):
            return s[len(prefix):]
    return s


def _join_continuations(lines: Sequence[Tuple[int, str]], lang: str) -> List[Tuple[int, str]]:
    """Join shell line continuations (`\\`, PowerShell `` ` ``, or cmd `^`)."""
    out: List[Tuple[int, str]] = []
    buf = ""
    start_line = 0
    is_ps = lang in ("powershell", "ps", "ps1", "pwsh")
    is_cmd = lang in ("cmd", "bat", "dos")

    for line_no, raw in lines:
        s = raw.rstrip()
        if not buf:
            stripped = _strip_prompt(s)
            if not stripped.strip() or stripped.lstrip().startswith("#") or stripped.lstrip().startswith("REM "):
                continue
            start_line = line_no
            cur = stripped
        else:
            cur = s.lstrip()

        continued = False
        if cur.endswith("\\") and not cur.endswith("\\\\"):
            buf = (buf + " " + cur[:-1]).strip() if buf else cur[:-1]
            continued = True
        elif is_ps and cur.endswith("`") and not cur.endswith("``"):
            buf = (buf + " " + cur[:-1]).strip() if buf else cur[:-1]
            continued = True
        elif is_cmd and cur.endswith("^"):
            buf = (buf + " " + cur[:-1]).strip() if buf else cur[:-1]
            continued = True
        else:
            joined = (buf + " " + cur).strip() if buf else cur
            out.append((start_line, joined))
            buf = ""

        if not continued and buf:
            out.append((start_line, buf))
            buf = ""

    if buf:
        out.append((start_line, buf))
    return out


def _split_shell_segments(command_line: str) -> List[str]:
    """Split a single command line on unquoted `&&`, `||`, `;`, `|`, ignoring trailing `#` comments."""
    segments: List[str] = []
    cur: List[str] = []
    in_single = False
    in_double = False
    i = 0
    n = len(command_line)

    while i < n:
        ch = command_line[i]
        if ch == "\\" and not in_single and i + 1 < n:
            cur.append(ch)
            cur.append(command_line[i + 1])
            i += 2
            continue
        if ch == "'" and not in_double:
            in_single = not in_single
            cur.append(ch)
            i += 1
            continue
        if ch == '"' and not in_single:
            in_double = not in_double
            cur.append(ch)
            i += 1
            continue
        if not in_single and not in_double:
            if ch == "#" and (i == 0 or command_line[i - 1].isspace()):
                break
            two = command_line[i : i + 2]
            if two in ("&&", "||"):
                seg = "".join(cur).strip()
                if seg:
                    segments.append(seg)
                cur = []
                i += 2
                continue
            if ch in (";", "|"):
                seg = "".join(cur).strip()
                if seg:
                    segments.append(seg)
                cur = []
                i += 1
                continue
        cur.append(ch)
        i += 1

    seg = "".join(cur).strip()
    if seg:
        segments.append(seg)
    return segments


def _tokenize_command(segment: str) -> List[str]:
    """Tokenize a shell command segment, tolerating Windows paths and doc placeholders."""
    try:
        lex = shlex.shlex(segment, posix=True)
        lex.whitespace_split = True
        lex.commenters = ""
        # Preserve Windows backslashes inside paths by only escaping quotes
        lex.escape = ""
        return list(lex)
    except ValueError:
        return segment.split()


def _is_oxideswarm_binary(token: str) -> bool:
    cleaned = token.strip("\"'")
    if not cleaned:
        return False
    # Exact lowercase basename match so title-case prose/diagrams ("OxideSwarm ...") are ignored.
    base = re.split(r"[/\\]", cleaned)[-1]
    return base in BINARY_BASENAMES


def _extract_invocation_tokens(tokens: List[str]) -> Optional[List[str]]:
    """If `tokens` runs oxideswarm (possibly after env/sudo/&), return tokens after the binary."""
    idx = 0
    n = len(tokens)
    while idx < n:
        tok = tokens[idx]
        if tok in ("&", "sudo", "env", "time", "nohup", "exec", "start"):
            idx += 1
            continue
        if ENV_ASSIGN_RE.match(tok):
            idx += 1
            continue
        if _is_oxideswarm_binary(tok):
            return tokens[idx + 1 :]
        return None
    return None


def extract_commands_from_markdown(text: str, rel_path: str) -> List[CommandInvocation]:
    """Extract runnable `oxideswarm` commands from fenced shell blocks in Markdown text."""
    invocations: List[CommandInvocation] = []
    in_fence = False
    fence_marker = ""
    fence_lang = ""
    block_lines: List[Tuple[int, str]] = []

    def flush_block() -> None:
        if fence_lang not in SHELL_FENCE_LANGS:
            return
        for line_no, joined in _join_continuations(block_lines, fence_lang):
            for seg in _split_shell_segments(joined):
                # Strip surrounding subshell parens/braces such as `{ ...; }`
                seg_clean = seg.strip()
                while seg_clean.startswith(("{", "(")) and len(seg_clean) > 1:
                    seg_clean = seg_clean[1:].lstrip()
                tokens = _tokenize_command(seg_clean)
                args = _extract_invocation_tokens(tokens)
                if args is not None:
                    invocations.append(
                        CommandInvocation(
                            file=rel_path,
                            line=line_no,
                            raw=seg_clean,
                            tokens=args,
                        )
                    )

    for line_no, line in enumerate(text.splitlines(), start=1):
        s = line.lstrip()
        if not in_fence:
            m = re.match(r"^(`{3,}|~{3,})\s*([A-Za-z0-9_+-]*)", s)
            if m:
                in_fence = True
                fence_marker = m.group(1)[0] * len(m.group(1))
                fence_lang = m.group(2).lower()
                block_lines = []
                continue
        else:
            if s.startswith(fence_marker[0] * len(fence_marker)) and s.strip() == fence_marker[0] * len(s.strip()):
                flush_block()
                in_fence = False
                fence_marker = ""
                fence_lang = ""
                block_lines = []
                continue
            block_lines.append((line_no, line))

    return invocations


def _is_placeholder(tok: str) -> bool:
    return (
        tok.startswith("<")
        or tok.startswith("[")
        or tok.startswith("$")
        or tok.startswith("%")
        or tok in ("...", "…")
        or "|" in tok
    )


def validate_invocation(inv: CommandInvocation, root_spec: CommandSpec) -> List[LintFinding]:
    """Validate subcommands and flags of a single CommandInvocation against `root_spec`."""
    findings: List[LintFinding] = []
    cur = root_spec
    tokens = inv.tokens
    i = 0
    n = len(tokens)
    seen_positional_at_level = False

    while i < n:
        tok = tokens[i]

        # Everything after `--` belongs to the remote command/script, not oxideswarm
        if tok == "--":
            break

        # Redirections (2>&1, >file, 2>file, <file) end/skip non-CLI tokens
        if re.match(r"^(?:\d?>|>>|<)", tok):
            if tok in (">", ">>", "<", "2>", "1>"):
                i += 2
            else:
                i += 1
            continue

        # Flag token
        if tok.startswith("-") and tok != "-":
            if _is_placeholder(tok) or tok.startswith("--<") or tok.startswith("--[") or tok.startswith("---"):
                i += 1
                continue

            if tok.startswith("--"):
                flag_name = tok.split("=", 1)[0]
                has_inline_val = "=" in tok
                if flag_name not in cur.flags:
                    findings.append(
                        LintFinding(
                            file=inv.file,
                            line=inv.line,
                            kind="unknown-flag",
                            subcommand=" ".join(cur.path) or "<root>",
                            token=flag_name,
                            snippet=inv.raw,
                        )
                    )
                elif not has_inline_val and flag_name in cur.value_flags:
                    i += 1  # consume value token
                i += 1
                continue

            # Short flag(s): e.g. `-v`, `-q`, `-o`, `-h`, `-V`
            if len(tok) == 2:
                if tok not in cur.flags:
                    findings.append(
                        LintFinding(
                            file=inv.file,
                            line=inv.line,
                            kind="unknown-flag",
                            subcommand=" ".join(cur.path) or "<root>",
                            token=tok,
                            snippet=inv.raw,
                        )
                    )
                elif tok in cur.value_flags:
                    i += 1  # consume value token
                i += 1
                continue

            # Combined short flags like `-vq` (ignore numeric negative literals like `-1`)
            if tok[1:].isdigit():
                i += 1
                continue
            for ch in tok[1:]:
                short = f"-{ch}"
                if short not in cur.flags:
                    findings.append(
                        LintFinding(
                            file=inv.file,
                            line=inv.line,
                            kind="unknown-flag",
                            subcommand=" ".join(cur.path) or "<root>",
                            token=short,
                            snippet=inv.raw,
                        )
                    )
                    break
            i += 1
            continue

        # Positional token: check if it descends into a subcommand
        if not seen_positional_at_level and cur.subcommands:
            if tok == "help":
                # `oxideswarm help [subcommand]` — do not flag trailing help targets
                break
            if tok in cur.subcommands:
                cur = cur.subcommands[tok]
                seen_positional_at_level = False
                i += 1
                continue
            if cur.requires_subcommand and not _is_placeholder(tok):
                findings.append(
                    LintFinding(
                        file=inv.file,
                        line=inv.line,
                        kind="unknown-subcommand",
                        subcommand=" ".join(cur.path) or "<root>",
                        token=tok,
                        snippet=inv.raw,
                    )
                )
                break
        seen_positional_at_level = True
        i += 1

    return findings


def default_doc_files(repo_root: Path) -> List[Path]:
    files: List[Path] = []
    readme = repo_root / "README.md"
    if readme.is_file():
        files.append(readme)
    guides_dir = repo_root / "docs" / "guides"
    if guides_dir.is_dir():
        files.extend(sorted(guides_dir.glob("*.md")))
    return files


def lint_files(
    paths: Sequence[Path],
    repo_root: Path,
    root_spec: CommandSpec,
) -> Tuple[int, List[LintFinding]]:
    total_commands = 0
    all_findings: List[LintFinding] = []
    for p in paths:
        try:
            rel = p.resolve().relative_to(repo_root.resolve()).as_posix()
        except ValueError:
            rel = p.as_posix()
        text = p.read_text(encoding="utf-8", errors="replace")
        invocations = extract_commands_from_markdown(text, rel)
        total_commands += len(invocations)
        for inv in invocations:
            all_findings.extend(validate_invocation(inv, root_spec))
    return total_commands, all_findings


def _count_subcommands(spec: CommandSpec) -> int:
    return 1 + sum(_count_subcommands(c) for c in spec.subcommands.values())


def main(argv: Optional[Sequence[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="Lint `oxideswarm` CLI invocations in README.md and docs/guides/*.md against live `--help`."
    )
    parser.add_argument(
        "--bin",
        dest="bin_path",
        default=os.environ.get("OXIDESWARM_BIN", "oxideswarm"),
        help="Path to oxideswarm binary (default: $OXIDESWARM_BIN or `oxideswarm` on PATH)",
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=Path(__file__).resolve().parent.parent,
        help="Repository root directory (default: parent of scripts/)",
    )
    parser.add_argument(
        "--files",
        nargs="+",
        type=Path,
        default=None,
        help="Explicit Markdown files to lint (default: README.md and docs/guides/*.md)",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit machine-readable JSON output",
    )
    args = parser.parse_args(argv)

    resolved_bin = shutil.which(args.bin_path) if not Path(args.bin_path).is_file() else args.bin_path
    if not resolved_bin:
        print(
            f"error: could not find oxideswarm binary {args.bin_path!r} (pass --bin <PATH> or set OXIDESWARM_BIN)",
            file=sys.stderr,
        )
        return 2

    try:
        root_spec = discover_cli_schema(make_subprocess_help_runner(resolved_bin))
    except Exception as exc:
        print(f"error: failed to inspect CLI help from {resolved_bin!r}: {exc}", file=sys.stderr)
        return 2

    target_files = list(args.files) if args.files else default_doc_files(args.root)
    if not target_files:
        print("error: no Markdown files found to lint", file=sys.stderr)
        return 2

    total_cmds, findings = lint_files(target_files, args.root, root_spec)
    node_count = _count_subcommands(root_spec)

    if args.json:
        payload = {
            "binary": str(resolved_bin),
            "cli_nodes_discovered": node_count,
            "files_scanned": len(target_files),
            "commands_checked": total_cmds,
            "findings": [f.to_dict() for f in findings],
        }
        print(json.dumps(payload, indent=2))
    else:
        print(
            f"Scanned {len(target_files)} files, {total_cmds} oxideswarm commands "
            f"against {node_count} CLI command nodes ({resolved_bin})."
        )
        if findings:
            for f in findings:
                print(
                    f"  FAIL {f.file}:{f.line} [{f.kind}] subcommand='{f.subcommand}' "
                    f"token='{f.token}' :: {f.snippet}"
                )
            print(f"Found {len(findings)} invalid command/flag reference(s).")
        else:
            print("PASS: 0 invalid subcommands or flags found.")

    return 1 if findings else 0


if __name__ == "__main__":
    raise SystemExit(main())
