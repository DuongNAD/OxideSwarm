#!/usr/bin/env python3
"""Tests for packaging/windows/verify_windows_service.ps1 security and scoping guards."""

import json
import os
import pathlib
import re
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
PS1_PATH = ROOT / "packaging" / "windows" / "verify_windows_service.ps1"
IS_WINDOWS = os.name == "nt"


class TestVerifyWindowsServiceHardening(unittest.TestCase):
    def test_static_contract_crlf_wql_and_literal_paths(self):
        raw = PS1_PATH.read_bytes()
        self.assertIn(b"\r\n", raw, "verify_windows_service.ps1 must use CRLF line endings")
        text = raw.decode("ascii")

        for helper in (
            "function Test-ValidServiceName",
            "function Test-IsSystemAccountName",
            "function Get-ExecutableFromPathName",
            "function Test-SafeRegularFile",
        ):
            self.assertIn(helper, text, f"missing helper: {helper}")

        # Must validate ServiceName before WQL / SCM queries.
        val_pos = text.find("Test-ValidServiceName -Name $ServiceName")
        wql_pos = text.find("Get-CimInstance -ClassName Win32_Service")
        self.assertGreater(val_pos, 0, "ServiceName validation call missing")
        self.assertGreater(wql_pos, val_pos, "ServiceName must be validated before Win32_Service query")

        # Must not use wildcard-expanding Get-ChildItem -Path $LogDir or bare Test-Path $LogDir/$exePath.
        self.assertIsNone(
            re.search(r"Get-ChildItem\s+-Path\s+\$LogDir", text),
            "must use Get-ChildItem -LiteralPath $LogDir",
        )
        self.assertIsNone(
            re.search(r"Test-Path\s+\$(?:LogDir|exePath)\b", text),
            "must use Test-Path -LiteralPath for $LogDir and $exePath",
        )
        # Must scope Session 0 process inspection to service PID / tree instead of global Get-Process -Name.
        self.assertIsNone(
            re.search(r'Get-Process\s+-Name\s+"rusty-grid"', text),
            "must scope Session 0 checks to service ProcessId/children rather than global process names",
        )

    @unittest.skipUnless(IS_WINDOWS, "requires Windows PowerShell 5.1")
    def test_wql_injection_refused_before_cim_query(self):
        # An unvalidated -Filter "Name='$ServiceName'" lets a single quote inject OR Name='EventLog'
        # and makes SCM-02 / SCM-03 inspect an unrelated Windows service!
        injected = "OxideSwarmNonexistent' OR Name='EventLog"
        res = subprocess.run(
            [
                "powershell",
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                str(PS1_PATH),
                "-ServiceName",
                injected,
                "-Format",
                "Json",
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            timeout=30,
        )
        self.assertNotEqual(res.returncode, 0, res.stdout)
        self.assertIn("Invalid -ServiceName", res.stdout)
        self.assertNotIn("EventLog", res.stdout.replace(injected, ""))

    @unittest.skipUnless(IS_WINDOWS, "requires Windows PowerShell 5.1")
    def test_helpers_and_literal_single_log_file_strict_mode(self):
        ps1_esc = str(PS1_PATH).replace("'", "''")
        with tempfile.TemporaryDirectory(prefix="ox-vsvc-") as tmp:
            tmp_esc = tmp.replace("'", "''")
            driver = pathlib.Path(tmp) / "test_helpers.ps1"
            script = f"""
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tokens = $null; $errs = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile('{ps1_esc}', [ref]$tokens, [ref]$errs)
if ($errs.Count -gt 0) {{ throw ("parse errors: " + ($errs -join '; ')) }}

$wanted = @(
    'Test-ValidServiceName',
    'Test-IsSystemAccountName',
    'Get-ExecutableFromPathName',
    'Test-SafeRegularFile'
)
$loaded = @()
foreach ($fnAst in $ast.FindAll({{ param($n) $n -is [System.Management.Automation.Language.FunctionDefinitionAst] }}, $true)) {{
    if ($fnAst.Name -in $wanted) {{
        . ([scriptblock]::Create($fnAst.Extent.Text))
        $loaded += $fnAst.Name
    }}
}}
foreach ($w in $wanted) {{
    if ($w -notin $loaded) {{ throw "missing helper: $w" }}
}}

# 1. Service name validation
if (-not (Test-ValidServiceName -Name 'OxideSwarmWorker')) {{ throw 'valid name rejected' }}
foreach ($bad in @('', "a' OR '1'='1", '..\\evil', 'a/b', 'bad name', 'a;b')) {{
    if (Test-ValidServiceName -Name $bad) {{ throw "bad name accepted: $bad" }}
}}

# 2. SYSTEM account classification
foreach ($sys in @('LocalSystem', 'localsystem', 'NT AUTHORITY\\SYSTEM', 'NT AUTHORITY\\LocalSystem', '  NT AUTHORITY\\SYSTEM  ')) {{
    if (-not (Test-IsSystemAccountName -AccountName $sys)) {{ throw "SYSTEM account missed: $sys" }}
}}
foreach ($nonSys in @('', 'NT SERVICE\\OxideSwarmWorker', 'NT AUTHORITY\\LocalService', 'NT AUTHORITY\\NetworkService')) {{
    if (Test-IsSystemAccountName -AccountName $nonSys) {{ throw "non-SYSTEM account misclassified: $nonSys" }}
}}

# 3. Executable extraction (quoted and unquoted with spaces)
$q = Get-ExecutableFromPathName -PathName '"C:\\Program Files\\OxideSwarm\\OxideSwarmService.exe" --config x'
if ($q -ne 'C:\\Program Files\\OxideSwarm\\OxideSwarmService.exe') {{ throw "quoted parse wrong: $q" }}
$u = Get-ExecutableFromPathName -PathName 'C:\\Program Files\\OxideSwarm\\oxideswarm.exe worker --port 8088'
if ($u -ne 'C:\\Program Files\\OxideSwarm\\oxideswarm.exe') {{ throw "unquoted spaced exe parse wrong: $u" }}
$s = Get-ExecutableFromPathName -PathName 'C:\\Oxide\\oxideswarm.exe worker'
if ($s -ne 'C:\\Oxide\\oxideswarm.exe') {{ throw "simple exe parse wrong: $s" }}

# 4. Safe regular file check refuses NTFS junction parent
$base = Join-Path '{tmp_esc}' 'logcase'
$realDir = Join-Path $base 'real'
New-Item -ItemType Directory -Path $realDir | Out-Null
$realLog = Join-Path $realDir 'worker.out.log'
Set-Content -LiteralPath $realLog -Value 'Registration accepted' -Encoding Ascii
if (-not (Test-SafeRegularFile -FilePath $realLog)) {{ throw 'regular file rejected' }}

$juncDir = Join-Path $base 'junc'
& cmd.exe /c mklink /J $juncDir $realDir | Out-Null
if ($LASTEXITCODE -ne 0) {{ throw 'mklink /J failed' }}
$viaJunc = Join-Path $juncDir 'worker.out.log'
if (Test-SafeRegularFile -FilePath $viaJunc) {{ throw 'file under NTFS junction accepted' }}
& cmd.exe /c rmdir $juncDir | Out-Null

Write-Output 'VERIFY_HELPERS_PASS'
"""
            driver.write_bytes(script.replace("\r\n", "\n").replace("\n", "\r\n").encode("ascii"))
            res = subprocess.run(
                ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(driver)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertEqual(res.returncode, 0, res.stdout)
            self.assertIn("VERIFY_HELPERS_PASS", res.stdout)

            # 5. Live JSON execution with literal brackets in LogDir and exactly 1 log file (PS 5.1 .Count check)
            lit_dir = pathlib.Path(tmp) / "logs[1]"
            lit_dir.mkdir()
            (lit_dir / "worker.out.log").write_text("Registration accepted\n", encoding="ascii")
            lit_esc = str(lit_dir).replace("'", "''")
            cli = subprocess.run(
                [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-Command",
                    f"& '{ps1_esc}' -ServiceName 'OxideSwarmMissingTestSvc999' -LogDir '{lit_esc}' -Format Json -RequireRunning:$false",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            data = json.loads(cli.stdout)
            checks = {c["TestId"]: c for c in data["Checks"]}
            self.assertTrue(checks["LOG-01"]["Passed"], checks["LOG-01"])
            self.assertEqual(checks["LOG-01"]["Metadata"]["LogFilesFound"], 1)
            self.assertTrue(checks["NET-01"]["Passed"], checks["NET-01"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
