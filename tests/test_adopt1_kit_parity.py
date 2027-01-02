#!/usr/bin/env python3
"""
tests/test_adopt1_kit_parity.py - Guard against version, method, and sheet drift in the ADOPT-1 study kit.

Standard library only; requires no built oxideswarm binary. Fails when:
- scripts/install.sh and scripts/install.ps1 pin different default release versions;
- scripts/study_timer.py CLI help example names a different release version;
- active templates in docs/study/2026-11-adopt-1/ name a different release version;
- docs/study/2026-11-adopt-1/measurement-sheet.md lists install methods that do not match
  scripts/study_timer.py ALLOWED_INSTALL_METHODS;
- docs/study/2026-11-adopt-1/participant-guide.md omits either English or Vietnamese sections
  or leaks facilitator solution CLI commands.

Run:   python3 tests/test_adopt1_kit_parity.py
"""

from __future__ import annotations

import importlib.util
import pathlib
import re
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
KIT_DIR = REPO_ROOT / "docs" / "study" / "2026-11-adopt-1"
INSTALL_SH = REPO_ROOT / "scripts" / "install.sh"
INSTALL_PS1 = REPO_ROOT / "scripts" / "install.ps1"
STUDY_TIMER = REPO_ROOT / "scripts" / "study_timer.py"

_VERSION_RE = re.compile(r"\b(\d+\.\d+\.\d+)\b")


def _load_study_timer():
    spec = importlib.util.spec_from_file_location("study_timer_parity", STUDY_TIMER)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def _installer_sh_version(text: str) -> str:
    m = re.search(r'^DEFAULT_VERSION="(\d+\.\d+\.\d+)"', text, re.MULTILINE)
    if not m:
        raise AssertionError("DEFAULT_VERSION not found in scripts/install.sh")
    return m.group(1)


def _installer_ps1_version(text: str) -> str:
    m = re.search(r"^\$DefaultVersion\s*=\s*'(\d+\.\d+\.\d+)'", text, re.MULTILINE)
    if not m:
        raise AssertionError("$DefaultVersion not found in scripts/install.ps1")
    return m.group(1)


def _study_timer_example_versions(text: str) -> list[str]:
    matches = re.findall(r"--release[^\n]*\(e\.g\.\s*(\d+\.\d+\.\d+)\)", text)
    if not matches:
        raise AssertionError("No --release example version found in scripts/study_timer.py")
    return matches


def _active_kit_versions(path: pathlib.Path) -> list[str]:
    """Extracts release versions from active kit files (ignoring IPv4 placeholders like 0.0.0.0)."""
    text = path.read_text(encoding="utf-8")
    return _extract_kit_versions_from_text(text)


def _extract_kit_versions_from_text(text: str) -> list[str]:
    versions: list[str] = []
    # Match `vX.Y.Z`, `--release X.Y.Z`, or table cell `` `X.Y.Z` `` while excluding IPv4 literals.
    pattern = re.compile(r"(?:--release\s+|(?<![A-Za-z0-9._-])v|`)(\d+\.\d+\.\d+)\b(?!\.\d)")
    for m in pattern.finditer(text):
        versions.append(m.group(1))
    return versions


class Adopt1KitParityTests(unittest.TestCase):
    def test_version_extractor_ignores_ipv4_and_captures_release_pins(self):
        sample = (
            "master --listen 0.0.0.0:8088 --master 127.0.0.1:8088 "
            "`v0.5.1` --release 0.4.10 | `0.4.4` |"
        )
        self.assertEqual(_extract_kit_versions_from_text(sample), ["0.5.1", "0.4.10", "0.4.4"])

    def test_installers_study_timer_and_kit_versions_match(self):
        sh_ver = _installer_sh_version(INSTALL_SH.read_text(encoding="utf-8"))
        ps1_ver = _installer_ps1_version(INSTALL_PS1.read_text(encoding="utf-8"))
        self.assertEqual(
            sh_ver,
            ps1_ver,
            f"scripts/install.sh ({sh_ver}) and scripts/install.ps1 ({ps1_ver}) disagree",
        )

        timer_versions = _study_timer_example_versions(STUDY_TIMER.read_text(encoding="utf-8"))
        for ver in timer_versions:
            self.assertEqual(
                ver,
                sh_ver,
                f"scripts/study_timer.py example ({ver}) disagrees with installers ({sh_ver})",
            )

        for name in ("README.md", "facilitator-sheet.md", "measurement-sheet.md"):
            path = KIT_DIR / name
            found = _active_kit_versions(path)
            self.assertTrue(found, f"expected at least one pinned release version in {path}")
            for ver in found:
                self.assertEqual(
                    ver,
                    sh_ver,
                    f"{path.name} names version {ver}, expected installer version {sh_ver}",
                )

    def test_measurement_sheet_install_methods_match_study_timer(self):
        study_timer = _load_study_timer()
        text = (KIT_DIR / "measurement-sheet.md").read_text(encoding="utf-8")
        m = re.search(r"Install method \(([^)]+)\)", text)
        self.assertIsNotNone(m, "Install method header not found in measurement-sheet.md")
        sheet_methods = tuple(re.findall(r"`([^`]+)`", m.group(1)))
        self.assertEqual(
            sheet_methods,
            tuple(study_timer.ALLOWED_INSTALL_METHODS),
            f"measurement-sheet.md install methods {sheet_methods!r} != study_timer {study_timer.ALLOWED_INSTALL_METHODS!r}",
        )

    def test_participant_guide_is_bilingual_goal_sheet_without_solution_commands(self):
        participant = (KIT_DIR / "participant-guide.md").read_text(encoding="utf-8")
        facilitator = (KIT_DIR / "facilitator-sheet.md").read_text(encoding="utf-8")

        self.assertIn("## English", participant)
        self.assertIn("## Tiếng Việt", participant)

        forbidden_solution_snippets = (
            "oxideswarm worker",
            "oxideswarm submit",
            "oxideswarm join",
            "oxideswarm members revoke",
            "oxideswarm.exe",
        )
        for snippet in forbidden_solution_snippets:
            self.assertNotIn(
                snippet,
                participant,
                f"participant-guide.md must stay a goal sheet and not leak solution command {snippet!r}",
            )

        for required_facilitator_snippet in (
            "oxideswarm worker --isolation fs",
            "oxideswarm submit --wait",
            "oxideswarm members revoke",
        ):
            self.assertIn(
                required_facilitator_snippet,
                facilitator,
                f"facilitator-sheet.md must keep reference solution command {required_facilitator_snippet!r}",
            )


if __name__ == "__main__":
    unittest.main()
