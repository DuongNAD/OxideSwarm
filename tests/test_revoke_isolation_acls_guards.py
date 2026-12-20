#!/usr/bin/env python3
"""Security hardening tests for windows/revoke-isolation-acls.ps1."""

import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT_PATH = ROOT / "windows" / "revoke-isolation-acls.ps1"
IS_WINDOWS = os.name == "nt"


class TestRevokeIsolationAclsGuards(unittest.TestCase):
    def test_static_contract_crlf_and_guards(self):
        raw = SCRIPT_PATH.read_bytes()
        self.assertIn(b"\r\n", raw, "windows/revoke-isolation-acls.ps1 must use CRLF line endings")
        text = raw.decode("utf-8")
        self.assertIn("Test-PathHasReparseComponent", text)
        self.assertIn("Refusing reparse point manifest", text)
        self.assertIn("Refusing wildcard or invalid path for icacls", text)
        self.assertIn("-2147024894", text)

    @unittest.skipUnless(IS_WINDOWS and shutil.which("powershell"), "requires Windows PowerShell")
    def test_refuses_reparse_manifest_normalizes_slash_paths_and_blocks_wildcards(self):
        with tempfile.TemporaryDirectory(prefix="ox-rev-guard-") as tmp:
            tmp_p = pathlib.Path(tmp)
            ps_env = {k: v for k, v in os.environ.items() if k.upper() != "PSMODULEPATH"}
            # Isolate LOCALAPPDATA so DeleteAppContainerProfile sweep never touches real user profile.
            fake_local = tmp_p / "localappdata"
            fake_local.mkdir()
            ps_env["LOCALAPPDATA"] = str(fake_local)
            ps_env["OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT"] = str(tmp_p / "isolated_scope")

            # 1. Manifest located under an NTFS directory junction must be refused without touching target!
            real_dir = tmp_p / "real_manifest_dir"
            real_dir.mkdir()
            real_manifest = real_dir / "windows_acl_grants.txt"
            real_manifest.write_text("", encoding="utf-8")
            junc_dir = tmp_p / "junc_manifest_dir"
            mk = subprocess.run(
                ["cmd.exe", "/c", "mklink", "/J", str(junc_dir), str(real_dir)],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                check=False,
            )
            self.assertEqual(mk.returncode, 0, mk.stdout)
            try:
                r_junc = subprocess.run(
                    [
                        "powershell",
                        "-NoProfile",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-File",
                        str(SCRIPT_PATH),
                        "-ManifestPath",
                        str(junc_dir / "windows_acl_grants.txt"),
                        "-RemoveManifest",
                        "-Force",
                    ],
                    env=ps_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(r_junc.returncode, 0, f"junction manifest unexpectedly exited 0:\n{r_junc.stdout}")
                self.assertTrue(real_manifest.is_file(), "junction manifest deleted real target!")
            finally:
                subprocess.run(["cmd.exe", "/c", "rmdir", str(junc_dir)], check=False)

            # 2. Leading-'/' path in manifest must be canonicalized to drive-qualified path before icacls (-DryRun),
            #    so icacls never misinterprets '/...' as a CLI switch; wildcards '*' must be refused.
            target_dir = tmp_p / "real_target"
            target_dir.mkdir()
            # Convert e.g. E:\ox-priv-tmp\...\real_target -> /ox-priv-tmp/.../real_target on same drive.
            drive, rest = os.path.splitdrive(str(target_dir))
            slash_target = rest.replace("\\", "/")
            manifest2 = tmp_p / "manifest2.txt"
            manifest2.write_text(
                f"{slash_target}\n{tmp_p}\\wild*card\n",
                encoding="utf-8",
            )
            r_dry = subprocess.run(
                [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(SCRIPT_PATH),
                    "-ManifestPath",
                    str(manifest2),
                    "-DryRun",
                ],
                cwd=drive + "\\",
                env=ps_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(r_dry.returncode, 0, r_dry.stdout)
            self.assertIn(f'[DryRun] icacls "{target_dir}"', r_dry.stdout, f"leading '/' not canonicalized:\n{r_dry.stdout}")
            self.assertNotIn(f'[DryRun] icacls "{slash_target}"', r_dry.stdout)
            self.assertNotIn("wild*card\" /remove", r_dry.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
