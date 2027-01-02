#!/usr/bin/env python3
"""Unit tests for scripts/check_function_length.py using synthetic Clippy JSON fixtures."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent.parent / "scripts" / "check_function_length.py"
SPEC = importlib.util.spec_from_file_location("check_function_length", SCRIPT_PATH)
assert SPEC is not None and SPEC.loader is not None
MOD = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MOD)


def make_diag(file_name: str, line_start: int, fn_line: str, lines: int, limit: int = 200) -> str:
    return json.dumps(
        {
            "reason": "compiler-message",
            "message": {
                "code": {"code": "clippy::too_many_lines"},
                "message": f"this function has too many lines ({lines}/{limit})",
                "spans": [
                    {
                        "file_name": file_name,
                        "line_start": line_start,
                        "is_primary": True,
                        "text": [{"text": fn_line}],
                    }
                ],
            },
        }
    )


class FunctionLengthCheckTests(unittest.TestCase):
    def _write(self, path: Path, content: str) -> Path:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8", newline="\n")
        return path

    def test_passing_run_at_allowlist_caps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            json_path = self._write(
                root / "clippy.jsonl",
                "\n".join(
                    [
                        json.dumps({"reason": "build-script-executed"}),
                        make_diag("crates/a/src/lib.rs", 10, "pub fn alpha() {", 250),
                        make_diag("crates/b/src/main.rs", 20, "async fn beta() {", 201),
                    ]
                ),
            )
            self._write(
                root / "allowlist.txt",
                "# comment\ncrates/a/src/lib.rs::alpha 250\ncrates/b/src/main.rs::beta 201\n",
            )
            rc = MOD.main(
                [
                    "--root",
                    str(root),
                    "--allowlist",
                    "allowlist.txt",
                    "--clippy-json",
                    str(json_path),
                    "--no-baseline",
                ]
            )
            self.assertEqual(rc, 0)

    def test_warns_when_function_shrinks_or_drops_below_limit(self) -> None:
        measured = [("crates/a/src/lib.rs::alpha", 220)]
        allowlist = {
            "crates/a/src/lib.rs::alpha": 260,
            "crates/a/src/lib.rs::removed": 210,
        }
        failures, warnings = MOD.evaluate(measured, allowlist)
        self.assertEqual(failures, [])
        self.assertEqual(len(warnings), 2)
        self.assertIn("260 to 220", warnings[0])
        self.assertIn("removed", warnings[1])

    def test_fails_for_unlisted_function_over_200_lines(self) -> None:
        measured = [("crates/a/src/lib.rs::too_big", 205)]
        failures, _ = MOD.evaluate(measured, {})
        self.assertEqual(len(failures), 1)
        self.assertIn("too_big", failures[0])
        self.assertIn("205", failures[0])

    def test_fails_when_listed_function_exceeds_allowlist(self) -> None:
        measured = [("crates/a/src/lib.rs::alpha", 251)]
        failures, _ = MOD.evaluate(measured, {"crates/a/src/lib.rs::alpha": 250})
        self.assertEqual(len(failures), 1)
        self.assertIn("above its allowlisted maximum 250", failures[0])

    def test_parse_allowlist_rejects_malformed_duplicate_and_below_limit(self) -> None:
        with self.assertRaises(ValueError):
            MOD.parse_allowlist("crates/a/src/lib.rs::alpha notanumber\n")
        with self.assertRaises(ValueError):
            MOD.parse_allowlist(
                "crates/a/src/lib.rs::alpha 250\ncrates/a/src/lib.rs::alpha 240\n"
            )
        with self.assertRaises(ValueError):
            MOD.parse_allowlist("crates/a/src/lib.rs::alpha 200\n")

    def test_parse_allowlist_preserves_hash_suffix_and_comments(self) -> None:
        parsed = MOD.parse_allowlist(
            "crates/a/src/lib.rs::dup#2 220 # inline note\n# full comment\n"
        )
        self.assertEqual(parsed, {"crates/a/src/lib.rs::dup#2": 220})

    def test_disambiguates_impl_types_and_duplicate_names(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write(
                root / "crates/core/src/m.rs",
                "impl Foo {\n    fn same() {}\n}\n\nimpl Bar {\n    fn same() {}\n}\n",
            )
            jsonl = "\n".join(
                [
                    make_diag("crates/core/src/m.rs", 2, "    fn same() {", 211),
                    make_diag("crates/core/src/m.rs", 6, "    fn same() {", 211),
                ]
            )
            parsed = MOD.parse_clippy_json(jsonl, root=root)
            self.assertEqual(
                parsed,
                [
                    ("crates/core/src/m.rs::Bar::same", 211),
                    ("crates/core/src/m.rs::Foo::same", 211),
                ],
            )

    def test_baseline_monotonicity_rejects_raised_cap_and_new_entry(self) -> None:
        base = {"crates/a/src/lib.rs::alpha": 250}
        raised = {"crates/a/src/lib.rs::alpha": 251}
        added = {
            "crates/a/src/lib.rs::alpha": 250,
            "crates/a/src/lib.rs::beta": 210,
        }
        shrunk = {}

        f_raised, _ = MOD.evaluate([("crates/a/src/lib.rs::alpha", 250)], raised, base)
        self.assertEqual(len(f_raised), 1)
        self.assertIn("raised from 250 to 251", f_raised[0])

        f_added, _ = MOD.evaluate([("crates/a/src/lib.rs::alpha", 250)], added, base)
        self.assertEqual(len(f_added), 1)
        self.assertIn("added to allowlist", f_added[0])

        f_shrunk, _ = MOD.evaluate([], shrunk, base)
        self.assertEqual(f_shrunk, [])

    def test_nonzero_clippy_subprocess_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._write(root / "allowlist.txt", "")
            fake = mock.Mock(returncode=101, stdout="", stderr="error: compile failed")
            with mock.patch.object(MOD.subprocess, "run", return_value=fake):
                rc = MOD.main(
                    [
                        "--root",
                        str(root),
                        "--allowlist",
                        "allowlist.txt",
                        "--no-baseline",
                    ]
                )
            self.assertEqual(rc, 1)


if __name__ == "__main__":
    unittest.main()
