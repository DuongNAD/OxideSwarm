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

    def test_windows_only_entries_enforced_on_windows_and_silent_on_linux(self) -> None:
        allow_text = (
            "# allowlist-version: 2\n"
            "crates/a/src/lib.rs::shared 240\n"
            "crates/tray/src/platform.rs::build_menu 262 windows\n"
            "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities 274 windows\n"
        )
        entries, ver = MOD.parse_allowlist_entries(allow_text)
        self.assertEqual(ver, 2)
        self.assertEqual(entries["crates/tray/src/platform.rs::build_menu"].platform, "windows")

        # On Linux: Windows-only functions are not compiled -> 0 errors, 0 spurious warnings.
        linux_measured = [("crates/a/src/lib.rs::shared", 240)]
        f_lin, w_lin = MOD.evaluate(linux_measured, entries, platform="linux")
        self.assertEqual(f_lin, [])
        self.assertEqual(w_lin, [])

        # On Linux: if a `windows`-tagged function IS compiled on Linux, fail loudly.
        bad_linux = [
            ("crates/a/src/lib.rs::shared", 240),
            ("crates/tray/src/platform.rs::build_menu", 262),
        ]
        f_bad_lin, _ = MOD.evaluate(bad_linux, entries, platform="linux")
        self.assertEqual(len(f_bad_lin), 1)
        self.assertIn("marked `windows`-only", f_bad_lin[0])

        # On Windows: at cap -> 0 errors, 0 warnings.
        win_measured = [
            ("crates/a/src/lib.rs::shared", 240),
            ("crates/tray/src/platform.rs::build_menu", 262),
            (
                "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities",
                274,
            ),
        ]
        f_win, w_win = MOD.evaluate(win_measured, entries, platform="windows")
        self.assertEqual(f_win, [])
        self.assertEqual(w_win, [])

        # On Windows: growing a Windows-only function above its cap MUST fail.
        win_grown = [
            ("crates/a/src/lib.rs::shared", 240),
            ("crates/tray/src/platform.rs::build_menu", 263),
            (
                "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities",
                274,
            ),
        ]
        f_grown, _ = MOD.evaluate(win_grown, entries, platform="windows")
        self.assertEqual(len(f_grown), 1)
        self.assertIn("build_menu", f_grown[0])
        self.assertIn("above its allowlisted maximum 262", f_grown[0])

        # On Windows: shrinking a Windows-only function emits a shrink warning.
        win_shrunk = [
            ("crates/a/src/lib.rs::shared", 240),
            ("crates/tray/src/platform.rs::build_menu", 250),
            (
                "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities",
                274,
            ),
        ]
        f_shr, w_shr = MOD.evaluate(win_shrunk, entries, platform="windows")
        self.assertEqual(f_shr, [])
        self.assertEqual(len(w_shr), 1)
        self.assertIn("262 to 250", w_shr[0])

    def test_multi_platform_list_enforced_on_windows_and_macos_silent_on_linux(self) -> None:
        allow_text = (
            "# allowlist-version: 2\n"
            "crates/a/src/lib.rs::shared 240\n"
            "crates/tray/src/platform.rs::build_menu 262 windows,macos\n"
            "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities 274 windows\n"
        )
        entries, ver = MOD.parse_allowlist_entries(allow_text)
        self.assertEqual(ver, 2)
        self.assertEqual(
            entries["crates/tray/src/platform.rs::build_menu"].platform, "windows,macos"
        )

        # On Linux: neither `windows,macos` nor `windows` applies -> 0 errors, 0 warnings.
        f_lin, w_lin = MOD.evaluate([("crates/a/src/lib.rs::shared", 240)], entries, platform="linux")
        self.assertEqual((f_lin, w_lin), ([], []))

        # On Linux: compiling a `windows,macos` function MUST fail.
        f_bad_lin, _ = MOD.evaluate(
            [
                ("crates/a/src/lib.rs::shared", 240),
                ("crates/tray/src/platform.rs::build_menu", 262),
            ],
            entries,
            platform="linux",
        )
        self.assertEqual(len(f_bad_lin), 1)
        self.assertIn("marked `windows,macos`-only", f_bad_lin[0])

        # On macOS: `build_menu` IS enforced (at cap -> clean; > cap -> fail; < cap -> warn),
        # while `windows`-only `spawn_with_security_capabilities` stays silent.
        f_mac_ok, w_mac_ok = MOD.evaluate(
            [
                ("crates/a/src/lib.rs::shared", 240),
                ("crates/tray/src/platform.rs::build_menu", 262),
            ],
            entries,
            platform="macos",
        )
        self.assertEqual((f_mac_ok, w_mac_ok), ([], []))

        f_mac_grow, _ = MOD.evaluate(
            [
                ("crates/a/src/lib.rs::shared", 240),
                ("crates/tray/src/platform.rs::build_menu", 263),
            ],
            entries,
            platform="macos",
        )
        self.assertEqual(len(f_mac_grow), 1)
        self.assertIn("build_menu", f_mac_grow[0])
        self.assertIn("above its allowlisted maximum 262", f_mac_grow[0])

        f_mac_shr, w_mac_shr = MOD.evaluate(
            [
                ("crates/a/src/lib.rs::shared", 240),
                ("crates/tray/src/platform.rs::build_menu", 250),
            ],
            entries,
            platform="macos",
        )
        self.assertEqual(f_mac_shr, [])
        self.assertEqual(len(w_mac_shr), 1)
        self.assertIn("262 to 250", w_mac_shr[0])

        # On Windows: BOTH `windows,macos` and `windows` entries are enforced.
        f_win_ok, w_win_ok = MOD.evaluate(
            [
                ("crates/a/src/lib.rs::shared", 240),
                ("crates/tray/src/platform.rs::build_menu", 262),
                (
                    "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities",
                    274,
                ),
            ],
            entries,
            platform="windows",
        )
        self.assertEqual((f_win_ok, w_win_ok), ([], []))

        f_win_grow, _ = MOD.evaluate(
            [
                ("crates/a/src/lib.rs::shared", 240),
                ("crates/tray/src/platform.rs::build_menu", 263),
                (
                    "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities",
                    274,
                ),
            ],
            entries,
            platform="windows",
        )
        self.assertEqual(len(f_win_grow), 1)
        self.assertIn("build_menu", f_win_grow[0])

    def test_platform_tag_validation_and_baseline_monotonicity(self) -> None:
        for bad in (
            "crates/a/src/lib.rs::alpha 250 solaris\n",
            "crates/a/src/lib.rs::alpha 250 windows extra\n",
            "crates/a/src/lib.rs::alpha 250 windows,\n",
            "crates/a/src/lib.rs::alpha 250 windows,windows\n",
            "crates/a/src/lib.rs::alpha 250 windows,unix\n",
            "crates/a/src/lib.rs::alpha 250 windows,linux,macos\n",
        ):
            with self.assertRaises(ValueError, msg=f"should reject: {bad!r}"):
                MOD.parse_allowlist_entries(bad)

        v1_base, v1_ver = MOD.parse_allowlist_entries("crates/a/src/lib.rs::shared 240\n")
        self.assertEqual(v1_ver, 1)

        # v1 -> v2 migration permits initial seeding of any non-Linux entry (`windows`, `macos`,
        # `windows,macos`), because v1 was generated on Linux and never saw those functions.
        v2_seeded, v2_ver = MOD.parse_allowlist_entries(
            "# allowlist-version: 2\n"
            "crates/a/src/lib.rs::shared 240\n"
            "crates/tray/src/platform.rs::build_menu 262 windows,macos\n"
            "crates/worker/src/win_only.rs::f 274 windows\n"
            "crates/worker/src/mac_only.rs::g 220 macos\n"
        )
        self.assertEqual(v2_ver, 2)
        f_mig, _ = MOD.evaluate(
            [("crates/a/src/lib.rs::shared", 240)],
            v2_seeded,
            v1_base,
            platform="linux",
            allowlist_version=v2_ver,
            base_version=v1_ver,
        )
        self.assertEqual(f_mig, [])

        # v1 -> v2 STILL rejects adding any entry that applies on Linux (`linux`, `unix`,
        # `windows,linux`, or unscoped) or raising an existing cap.
        v2_sneak, _ = MOD.parse_allowlist_entries(
            "# allowlist-version: 2\n"
            "crates/a/src/lib.rs::shared 241\n"
            "crates/a/src/lib.rs::new_shared 210\n"
            "crates/a/src/lib.rs::new_linux 210 linux\n"
            "crates/a/src/lib.rs::new_unix 210 unix\n"
            "crates/a/src/lib.rs::new_win_lin 210 windows,linux\n"
            "crates/tray/src/platform.rs::build_menu 262 windows,macos\n"
        )
        f_sneak, _ = MOD.evaluate(
            [("crates/a/src/lib.rs::shared", 240)],
            v2_sneak,
            v1_base,
            platform="linux",
            allowlist_version=2,
            base_version=1,
        )
        self.assertEqual(len(f_sneak), 5)

        # Once on v2, adding another entry, re-tagging, or downgrading to v1 MUST fail.
        v2_more_win, _ = MOD.parse_allowlist_entries(
            "# allowlist-version: 2\n"
            "crates/a/src/lib.rs::shared 240\n"
            "crates/tray/src/platform.rs::build_menu 262 windows,macos\n"
            "crates/worker/src/win_only.rs::f 274 windows\n"
            "crates/worker/src/mac_only.rs::g 220 macos\n"
            "crates/worker/src/new_win.rs::extra 220 windows\n"
        )
        f_more, _ = MOD.evaluate(
            [("crates/a/src/lib.rs::shared", 240)],
            v2_more_win,
            v2_seeded,
            platform="linux",
            allowlist_version=2,
            base_version=2,
        )
        self.assertEqual(len(f_more), 1)
        self.assertIn("added to allowlist", f_more[0])

        v2_retagged, _ = MOD.parse_allowlist_entries(
            "# allowlist-version: 2\n"
            "crates/a/src/lib.rs::shared 240 windows\n"
            "crates/tray/src/platform.rs::build_menu 262 windows,macos\n"
            "crates/worker/src/win_only.rs::f 274 windows\n"
            "crates/worker/src/mac_only.rs::g 220 macos\n"
        )
        f_retag, _ = MOD.evaluate(
            [],
            v2_retagged,
            v2_seeded,
            platform="linux",
            allowlist_version=2,
            base_version=2,
        )
        self.assertEqual(len(f_retag), 1)
        self.assertIn("platform scope changed", f_retag[0])

        f_down, _ = MOD.evaluate(
            [("crates/a/src/lib.rs::shared", 240)],
            v1_base,
            v2_seeded,
            platform="linux",
            allowlist_version=1,
            base_version=2,
        )
        self.assertTrue(any("downgraded" in msg for msg in f_down))

    def test_repo_allowlist_parses_and_handles_linux_macos_and_windows_cli(self) -> None:
        repo_root = SCRIPT_PATH.parent.parent
        allow_path = repo_root / MOD.DEFAULT_ALLOWLIST
        entries, ver = MOD.parse_allowlist_entries(
            allow_path.read_text(encoding="utf-8"), MOD.DEFAULT_ALLOWLIST
        )
        self.assertEqual(ver, 2)
        for key, cap, plat in (
            ("crates/tray/src/platform.rs::build_menu", 262, "windows,macos"),
            (
                "crates/worker/src/isolation/windows/mod.rs::WindowsAppContainerGuard::create_blocking",
                378,
                "windows",
            ),
            (
                "crates/worker/src/isolation/windows/spawn.rs::spawn_with_security_capabilities",
                274,
                "windows",
            ),
        ):
            self.assertIn(key, entries)
            self.assertEqual(entries[key].max_lines, cap)
            self.assertEqual(entries[key].platform, plat)

        # Synthetic Linux, macOS, and Windows runs against the real allowlist.
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            for plat in ("linux", "macos", "windows"):
                measured = [
                    (k, e.max_lines)
                    for k, e in entries.items()
                    if MOD.platform_matches(e.platform, plat)
                ]
                f_p, w_p = MOD.evaluate(measured, entries, platform=plat)
                self.assertEqual((f_p, w_p), ([], []), msg=f"platform={plat}")
            # Smoke-check `--platform` flag wiring via main().
            clippy_file = self._write(
                tmp_path / "empty.jsonl",
                make_diag("crates/a/src/lib.rs", 1, "fn alpha() {", 250),
            )
            allow_file = self._write(
                tmp_path / "allow.txt",
                "# allowlist-version: 2\ncrates/a/src/lib.rs::alpha 250\ncrates/w/src/w.rs::wm 260 windows,macos\n",
            )
            self.assertEqual(
                MOD.main(
                    [
                        "--root",
                        str(tmp_path),
                        "--allowlist",
                        allow_file.name,
                        "--clippy-json",
                        str(clippy_file),
                        "--platform",
                        "linux",
                        "--no-baseline",
                    ]
                ),
                0,
            )


if __name__ == "__main__":
    unittest.main()
