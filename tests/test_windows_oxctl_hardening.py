#!/usr/bin/env python3
"""Tests for windows/oxctl.ps1 CLI arg quoting, port/PID/reparse safety, and bounded log scanning."""

import os
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
PS1_PATH = ROOT / "windows" / "oxctl.ps1"
IS_WINDOWS = os.name == "nt"


class TestWindowsOxctlHardening(unittest.TestCase):
    def test_static_contract_crlf_and_helpers(self):
        raw = PS1_PATH.read_bytes()
        self.assertIn(b"\r\n", raw, "windows/oxctl.ps1 must use CRLF line endings")
        text = raw.decode("ascii")

        for helper in (
            "function Test-ValidPortString",
            "function Format-QuotedCliArg",
            "function Test-SafePathNoReparse",
            "function Get-DefaultWorkerName",
            "function Test-LogContains",
        ):
            self.assertIn(helper, text, f"missing helper: {helper}")

        # Must not blindly dereference $env:COMPUTERNAME.ToLower() (crashes when unset).
        self.assertNotIn("$env:COMPUTERNAME.ToLower()", text)
        # Must not blindly read entire arbitrarily large log files in Test-LogContains.
        self.assertIn("Seek(", text)

    @unittest.skipUnless(IS_WINDOWS, "requires Windows PowerShell 5.1")
    def test_helpers_and_live_validation_guards(self):
        ps1_esc = str(PS1_PATH).replace("'", "''")
        with tempfile.TemporaryDirectory(prefix="ox-oxctl-") as tmp:
            tmp_esc = tmp.replace("'", "''")
            driver = pathlib.Path(tmp) / "test_oxctl_helpers.ps1"
            script = f"""
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tokens = $null; $errs = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile('{ps1_esc}', [ref]$tokens, [ref]$errs)
if ($errs.Count -gt 0) {{ throw ("parse errors: " + ($errs -join '; ')) }}

$wanted = @(
    'Test-ValidPortString',
    'Format-QuotedCliArg',
    'Test-SafePathNoReparse',
    'Get-DefaultWorkerName',
    'Test-LogContains'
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

# 1. Port validation rejects 0, >65535, and flag injection
foreach ($goodPort in @('1', '8080', '8088', '65535')) {{
    if (-not (Test-ValidPortString -Port $goodPort)) {{ throw "valid port rejected: $goodPort" }}
}}
foreach ($badPort in @('', '0', '-1', '65536', '8088 --insecure', 'abc')) {{
    if (Test-ValidPortString -Port $badPort) {{ throw "bad port accepted: $badPort" }}
}}

# 2. Quoted CLI arg rejects embedded quotes/control chars and neutralizes trailing backslash
$qPath = Format-QuotedCliArg -Value 'C:\\path with space\\cluster.secret' -Label 'SecretFile'
if ($qPath -ne '"C:\\path with space\\cluster.secret"') {{ throw "unexpected quoted path: $qPath" }}
$qSlash = Format-QuotedCliArg -Value 'C:\\dir\\' -Label 'Dir'
if ($qSlash -ne '"C:\\dir\\\\"') {{ throw "trailing backslash not escaped for CommandLineToArgvW: $qSlash" }}
foreach ($inj in @('foo" --insecure', "foo`nbar", "foo`0bar")) {{
    $threw = $false
    try {{ [void](Format-QuotedCliArg -Value $inj -Label 'Arg') }} catch {{ $threw = $true }}
    if (-not $threw) {{ throw "unsafe CLI arg was not rejected: $inj" }}
}}

# 3. Default worker name never throws even if COMPUTERNAME is empty
$wn = Get-DefaultWorkerName -ComputerName ''
if ([string]::IsNullOrWhiteSpace($wn) -or -not $wn.EndsWith('-worker')) {{
    throw "unexpected default worker name: $wn"
}}

# 4. Reparse-point check refuses NTFS junction ancestor or target
$base = Join-Path '{tmp_esc}' 'reparse_case'
$realDir = Join-Path $base 'real'
New-Item -ItemType Directory -Path $realDir | Out-Null
$juncDir = Join-Path $base 'junc'
& cmd.exe /c mklink /J $juncDir $realDir | Out-Null
if ($LASTEXITCODE -ne 0) {{ throw 'mklink /J failed' }}
if (-not (Test-SafePathNoReparse -TargetPath (Join-Path $realDir 'master.pid'))) {{
    throw 'safe path under regular dir rejected'
}}
if (Test-SafePathNoReparse -TargetPath $juncDir) {{
    throw 'NTFS junction target accepted'
}}
if (Test-SafePathNoReparse -TargetPath (Join-Path $juncDir 'master.pid')) {{
    throw 'path under NTFS junction ancestor accepted'
}}
& cmd.exe /c rmdir $juncDir | Out-Null

# 5. Test-LogContains bounds reads to tail window (finds match at end of >300 KiB log and skips old match >300 KiB back)
$bigLog = Join-Path $base 'big.log'
$pad = ('x' * 1023) + "`n"
$sb = New-Object System.Text.StringBuilder
[void]$sb.Append("OLD_MARKER_ONLY_AT_START`n")
for ($i = 0; $i -lt 320; $i++) {{ [void]$sb.Append($pad) }}
[void]$sb.Append("Registration accepted`n")
[IO.File]::WriteAllText($bigLog, $sb.ToString(), [System.Text.Encoding]::ASCII)
if (-not (Test-LogContains -Path $bigLog -Pattern 'Registration accepted')) {{
    throw 'Test-LogContains missed tail marker in >300 KiB log'
}}
if (Test-LogContains -Path $bigLog -Pattern 'OLD_MARKER_ONLY_AT_START') {{
    throw 'Test-LogContains scanned unbounded file instead of bounded tail window'
}}
if (Test-LogContains -Path (Join-Path $base 'does_not_exist.log') -Pattern 'anything') {{
    throw 'missing log falsely matched'
}}

Write-Output 'OXCTL_HELPERS_PASS'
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
            self.assertIn("OXCTL_HELPERS_PASS", res.stdout)

            # 6. Live CLI rejects invalid OXIDESWARM_CLUSTER_PORT fail-closed
            env = dict(os.environ)
            env["OXIDESWARM_CLUSTER_PORT"] = "8088 --insecure"
            env["OXIDESWARM_HOME"] = tmp
            bad_port = subprocess.run(
                ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(PS1_PATH), "status"],
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=30,
            )
            self.assertNotEqual(bad_port.returncode, 0, bad_port.stdout)
            self.assertIn("OXIDESWARM_CLUSTER_PORT", bad_port.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
