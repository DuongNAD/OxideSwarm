"""Unit tests for scripts/lint_docs_commands.py (R23 docs command linter)."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "scripts" / "lint_docs_commands.py"
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import lint_docs_commands as ldc  # noqa: E402


FAKE_HELP_TREE = {
    (): """\
Distributed computing framework

Usage: oxideswarm [OPTIONS] <COMMAND>

Commands:
  master  Start master coordinator node
  worker  Start worker compute node
  submit  Submit a task
  help    Print this message or the help of the given subcommand(s)

Options:
  -v, --verbose             Increase logging verbosity
  -q, --quiet               Suppress non-essential output
      --secret-file <PATH>  Secret file path
  -h, --help                Print help
  -V, --version             Print version
""",
    ("master",): """\
Start master coordinator node

Usage: oxideswarm master [OPTIONS]

Options:
      --listen <ADDR>          Cluster bind address
      --dashboard-port <PORT>  Dashboard HTTP port
      --p2p                    Enable P2P
  -v, --verbose                Increase logging verbosity
  -h, --help                   Print help
""",
    ("worker",): """\
Start worker compute node

Usage: oxideswarm worker [OPTIONS] [COMMAND]

Commands:
  pause   Pause worker
  limits  Get or set limits
  help    Print help

Options:
      --master <ADDR>              Master address
      --name <NAME>                Worker name
      --isolation <LEVEL>          Isolation level
      --isolation-read-dir <DIR>   Allow read dir [alias: --allow-read-dir]
      --workspaces                 Enable workspaces
  -h, --help                       Print help
""",
    ("worker", "pause"): """\
Pause worker

Usage: oxideswarm worker pause [OPTIONS]

Options:
      --until <WHEN>  Pause until
      --name <NAME>   Worker name
      --json          JSON output
  -h, --help          Print help
""",
    ("worker", "limits"): """\
Get or set limits

Usage: oxideswarm worker limits <COMMAND>

Commands:
  get   Show limits
  set   Update limits
  help  Print help

Options:
  -h, --help  Print help
""",
    ("worker", "limits", "get"): """\
Show limits

Usage: oxideswarm worker limits get [OPTIONS]

Options:
      --name <NAME>  Worker name
      --json         JSON output
  -h, --help         Print help
""",
    ("worker", "limits", "set"): """\
Update limits

Usage: oxideswarm worker limits set [OPTIONS] <KEY> <VALUE>

Options:
      --name <NAME>  Worker name
      --json         JSON output
  -h, --help         Print help
""",
    ("submit",): """\
Submit a task

Usage: oxideswarm submit [OPTIONS] [-- <ARGS>...]

Options:
      --master <ADDR>              Master address
      --os <OS>                    Target OS
      --require-isolation <LEVEL>  Required isolation
      --input <LOCAL[:SANDBOX]>    Stage input [alias: --file]
  -o, --output-asset <PATH>        Output asset path
      --wait                       Wait for completion
  -h, --help                       Print help
""",
}


def _fake_spec() -> ldc.CommandSpec:
    return ldc.discover_cli_schema(lambda path: FAKE_HELP_TREE[path])


def test_script_and_test_are_lf_only() -> None:
    for p in (SCRIPT, Path(__file__)):
        raw = p.read_bytes()
        assert b"\r" not in raw, f"{p.name} must use LF line endings only"


def test_discover_schema_parses_nested_subcommands_and_aliases() -> None:
    spec = _fake_spec()
    assert set(spec.subcommands.keys()) == {"master", "worker", "submit"}
    assert spec.requires_subcommand is True
    assert "--allow-read-dir" in spec.subcommands["worker"].flags
    assert "--allow-read-dir" in spec.subcommands["worker"].value_flags
    assert "--file" in spec.subcommands["submit"].flags
    assert "-o" in spec.subcommands["submit"].value_flags
    assert "set" in spec.subcommands["worker"].subcommands["limits"].subcommands


def test_valid_markdown_commands_pass_including_continuations_and_double_dash() -> None:
    md = """\
# Guide

```bash
$ oxideswarm master --listen 127.0.0.1:8088 --dashboard-port=18080 --p2p
oxideswarm worker --master 127.0.0.1:8088 \\
  --name demo-win --allow-read-dir /opt/py --workspaces
oxideswarm worker --name demo-win pause --until 1h --json
oxideswarm worker limits set --name demo-win no_gpu_tasks true
oxideswarm submit --os windows --require-isolation fs --file ./a:a -o out.glb --wait -- cargo test --lib --bogus-remote-flag
```

```powershell
PS> .\\target\\release\\oxideswarm.exe submit `
  --master 127.0.0.1:8088 `
  --os macos `
  --wait -- pytest --nonexistent-pytest-flag
```

```
# ASCII art with brand name must not be mistaken for the lowercase CLI binary
OxideSwarm Native Diagram -> OxideSwarm Worker
```

```text
# Output block should be skipped
oxideswarm submit --removed-flag-in-error-output
```
"""
    spec = _fake_spec()
    invocations = ldc.extract_commands_from_markdown(md, "docs/guides/sample.md")
    assert len(invocations) == 6
    findings = []
    for inv in invocations:
        findings.extend(ldc.validate_invocation(inv, spec))
    assert findings == [], f"Unexpected findings: {findings}"


def test_detects_unknown_flags_and_unknown_subcommands() -> None:
    md = """\
```bash
oxideswarm submit --require-os windows --wait -- hostname
oxideswarm worker limits bogus-action
oxideswarm nonexistent-subcmd --foo
oxideswarm submit -Z --wait -- hostname
```
"""
    spec = _fake_spec()
    invocations = ldc.extract_commands_from_markdown(md, "docs/guides/broken.md")
    assert len(invocations) == 4
    findings = []
    for inv in invocations:
        findings.extend(ldc.validate_invocation(inv, spec))

    pairs = [(f.kind, f.subcommand, f.token) for f in findings]
    assert ("unknown-flag", "submit", "--require-os") in pairs
    assert ("unknown-subcommand", "worker limits", "bogus-action") in pairs
    assert ("unknown-subcommand", "<root>", "nonexistent-subcmd") in pairs
    assert ("unknown-flag", "submit", "-Z") in pairs


def test_cli_end_to_end_against_fake_binary_exit_codes_and_json() -> None:
    with tempfile.TemporaryDirectory(prefix="ox-lint-docs-") as td:
        tmp = Path(td)
        fake_py = tmp / "fake_ox.py"
        fake_py.write_text(
            "import json, sys\n"
            f"TREE = {FAKE_HELP_TREE!r}\n"
            "args = [a for a in sys.argv[1:] if a != '--help']\n"
            "key = tuple(args)\n"
            "if key not in TREE:\n"
            "    sys.stderr.write(f'unknown help path: {key}\\n')\n"
            "    sys.exit(2)\n"
            "sys.stdout.write(TREE[key])\n",
            encoding="utf-8",
            newline="\n",
        )
        if sys.platform == "win32":
            fake_bin = tmp / "fake_oxideswarm.cmd"
            fake_bin.write_text(f'@"{sys.executable}" "{fake_py}" %*\r\n', encoding="ascii", newline="")
        else:
            fake_bin = tmp / "fake_oxideswarm"
            fake_bin.write_text(f'#!/usr/bin/env sh\nexec "{sys.executable}" "{fake_py}" "$@"\n', encoding="utf-8", newline="\n")
            fake_bin.chmod(0o755)

        good_doc = tmp / "good.md"
        good_doc.write_text("```bash\noxideswarm submit --os linux --wait -- uname -a\n```\n", encoding="utf-8")
        bad_doc = tmp / "bad.md"
        bad_doc.write_text("```bash\noxideswarm submit --require-os linux --wait -- uname -a\n```\n", encoding="utf-8")

        r_ok = subprocess.run(
            [sys.executable, str(SCRIPT), "--bin", str(fake_bin), "--root", str(tmp), "--files", str(good_doc), "--json"],
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert r_ok.returncode == 0, r_ok.stdout + r_ok.stderr
        data_ok = json.loads(r_ok.stdout)
        assert data_ok["commands_checked"] == 1
        assert data_ok["findings"] == []

        r_bad = subprocess.run(
            [sys.executable, str(SCRIPT), "--bin", str(fake_bin), "--root", str(tmp), "--files", str(bad_doc), "--json"],
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert r_bad.returncode == 1, r_bad.stdout + r_bad.stderr
        data_bad = json.loads(r_bad.stdout)
        assert len(data_bad["findings"]) == 1
        assert data_bad["findings"][0]["token"] == "--require-os"

        r_missing = subprocess.run(
            [sys.executable, str(SCRIPT), "--bin", str(tmp / "does-not-exist-bin")],
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert r_missing.returncode == 2
