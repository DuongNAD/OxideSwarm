#!/usr/bin/env python3
"""Unit tests for scripts/assemble_changelog.py and changelog.d/ fragment validation."""

from __future__ import annotations

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
SCRIPT_PATH = ROOT / "scripts" / "assemble_changelog.py"


def load_module():
    spec = importlib.util.spec_from_file_location("assemble_changelog", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


SAMPLE_CHANGELOG = (
    "# Changelog\n\n"
    "All notable changes to OxideSwarm are documented in this file.\n"
    "The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n"
    "## [Unreleased]\n\n"
    "### Fixed\n"
    "- Existing unreleased fix (`#533`).\n\n"
    "## [0.4.7] - 2026-12-02\n\n"
    "Prior release body stays verbatim.\n"
)


class FragmentValidationTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_module()

    def test_valid_single_and_multi_section_and_wire_heading(self):
        parsed = self.mod.parse_fragment_text(
            (
                "### Wire change (protocol 11)\n"
                "- Bump protocol version.\n\n"
                "### Added\n"
                "- Feature A line 1\n"
                "  continuation line 2.\n"
            ).encode("utf-8"),
            "386-train.md",
        )
        self.assertEqual(
            list(parsed.keys()),
            ["Wire change (protocol 11)", "Added"],
        )
        self.assertEqual(len(parsed["Added"]), 1)
        self.assertIn("continuation line 2.", parsed["Added"][0])

    def test_rejects_bom_crlf_empty_bad_heading_release_header_and_orphan_text(self):
        bad_cases = [
            (b"\xef\xbb\xbf### Fixed\n- Bom.\n", "BOM"),
            (b"### Fixed\r\n- Crlf.\r\n", "CRLF"),
            (b"   \n\n", "empty"),
            (b"### Bogus\n- Unknown section.\n", "unknown section"),
            (b"## [0.4.8] - 2026-12-03\n### Fixed\n- Nope.\n", "level-2 release heading"),
            (b"- Bullet without heading.\n", "before any"),
            (b"### Fixed\nPlain text line.\n", "expected"),
            (b"### Fixed\n", "no bullet items"),
        ]
        for raw, needle in bad_cases:
            with self.subTest(needle=needle):
                with self.assertRaises(self.mod.FragmentError) as ctx:
                    self.mod.parse_fragment_text(raw, "bad.md")
                self.assertIn(needle.lower(), str(ctx.exception).lower())

    def test_rejects_bad_filenames_and_nested_dirs(self):
        with tempfile.TemporaryDirectory() as tmp:
            fdir = Path(tmp) / "changelog.d"
            fdir.mkdir()
            (fdir / "README.md").write_text("# ignored\n", encoding="utf-8", newline="\n")
            (fdir / "BadCase.md").write_text("### Fixed\n- Bad name.\n", encoding="utf-8", newline="\n")
            with self.assertRaises(self.mod.FragmentError):
                self.mod.iter_fragment_files(fdir)
            (fdir / "BadCase.md").unlink()
            (fdir / "nested").mkdir()
            with self.assertRaises(self.mod.FragmentError):
                self.mod.iter_fragment_files(fdir)


class AssemblyTests(unittest.TestCase):
    def setUp(self):
        self.mod = load_module()

    def test_dry_run_vs_apply_release_assembly_and_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fdir = root / "changelog.d"
            fdir.mkdir()
            (fdir / "README.md").write_text("# Docs\n", encoding="utf-8", newline="\n")
            (fdir / "541-feature.md").write_text(
                "### Added\n- Feature 541.\n", encoding="utf-8", newline="\n"
            )
            (fdir / "542-fix.md").write_text(
                "### Fixed\n- Fix 542.\n", encoding="utf-8", newline="\n"
            )
            cl = root / "CHANGELOG.md"
            cl.write_text(SAMPLE_CHANGELOG, encoding="utf-8", newline="\n")

            rc_dry = self.mod.main(
                [
                    "--fragments-dir",
                    str(fdir),
                    "--changelog",
                    str(cl),
                    "--version",
                    "0.4.8",
                    "--date",
                    "2026-12-03",
                    "--dry-run",
                ]
            )
            self.assertEqual(rc_dry, 0)
            self.assertEqual(cl.read_text(encoding="utf-8"), SAMPLE_CHANGELOG)
            self.assertTrue((fdir / "541-feature.md").exists())

            rc_apply = self.mod.main(
                [
                    "--fragments-dir",
                    str(fdir),
                    "--changelog",
                    str(cl),
                    "--version",
                    "0.4.8",
                    "--date",
                    "2026-12-03",
                    "--apply",
                ]
            )
            self.assertEqual(rc_apply, 0)
            result = cl.read_text(encoding="utf-8")
            self.assertNotIn("\r", result)
            self.assertIn("## [Unreleased]\n\n## [0.4.8] - 2026-12-03\n", result)
            self.assertIn("### Added\n- Feature 541.", result)
            self.assertIn("### Fixed\n- Existing unreleased fix (`#533`).\n- Fix 542.", result)
            self.assertTrue(result.endswith("## [0.4.7] - 2026-12-02\n\nPrior release body stays verbatim.\n"))
            self.assertLess(result.index("### Added"), result.index("### Fixed"))
            self.assertTrue((fdir / "README.md").exists())
            self.assertFalse((fdir / "541-feature.md").exists())
            self.assertFalse((fdir / "542-fix.md").exists())

    def test_unreleased_apply_merges_without_deleting_fragments(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fdir = root / "changelog.d"
            fdir.mkdir()
            (fdir / "550-doc.md").write_text(
                "### Documentation\n- Guide update.\n", encoding="utf-8", newline="\n"
            )
            cl = root / "CHANGELOG.md"
            cl.write_text(SAMPLE_CHANGELOG, encoding="utf-8", newline="\n")
            rc = self.mod.main(
                [
                    "--fragments-dir",
                    str(fdir),
                    "--changelog",
                    str(cl),
                    "--unreleased",
                    "--apply",
                ]
            )
            self.assertEqual(rc, 0)
            result = cl.read_text(encoding="utf-8")
            self.assertIn("## [Unreleased]\n\n### Fixed\n- Existing unreleased fix (`#533`).\n\n### Documentation\n- Guide update.", result)
            self.assertTrue((fdir / "550-doc.md").exists())

    def test_repo_changelog_d_passes_check(self):
        rc = self.mod.main(["--fragments-dir", str(ROOT / "changelog.d"), "--check"])
        self.assertEqual(rc, 0)


if __name__ == "__main__":
    unittest.main()
