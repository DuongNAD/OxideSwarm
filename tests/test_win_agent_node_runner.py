#!/usr/bin/env python3
"""Tests for packaging/agent_mesh/windows/run_agent_node.ps1 path resolution and security warnings."""

import os
import pathlib
import subprocess
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
PS1_PATH = ROOT / "packaging" / "agent_mesh" / "windows" / "run_agent_node.ps1"
IS_WINDOWS = os.name == "nt"


class TestWindowsAgentNodeRunner(unittest.TestCase):
    def test_static_contract_crlf_depth_and_helpers(self):
        raw = PS1_PATH.read_bytes()
        self.assertIn(b"\r\n", raw, "run_agent_node.ps1 must use CRLF line endings")
        text = raw.decode("ascii")

        for helper in (
            "function Resolve-RepoRootFromScript",
            "function Test-SafeRegularFile",
            "function Resolve-AgentNodeTarget",
            "function Get-HubSecurityWarnings",
        ):
            self.assertIn(helper, text, f"missing helper: {helper}")

        # Must not use broken two-level ..\..\scripts\agent_node.py (packaging/agent_mesh/windows is 3 levels deep).
        self.assertNotIn(r"..\..\scripts\agent_node.py", text)
        self.assertNotIn(r"..\..\target\release\agent-mesh.exe", text)
        # Must not crash when COMPUTERNAME is unset.
        self.assertNotIn("$env:COMPUTERNAME.ToLower()", text)

    @unittest.skipUnless(IS_WINDOWS, "requires Windows PowerShell 5.1")
    def test_helpers_path_resolution_warnings_and_fail_closed(self):
        ps1_esc = str(PS1_PATH).replace("'", "''")
        root_esc = str(ROOT).replace("'", "''")
        script_dir_esc = str(PS1_PATH.parent).replace("'", "''")
        with tempfile.TemporaryDirectory(prefix="ox-runnode-") as tmp:
            tmp_esc = tmp.replace("'", "''")
            driver = pathlib.Path(tmp) / "test_runner.ps1"
            script = f"""
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tokens = $null; $errs = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile('{ps1_esc}', [ref]$tokens, [ref]$errs)
if ($errs.Count -gt 0) {{ throw ("parse errors: " + ($errs -join '; ')) }}

$wanted = @(
    'Resolve-RepoRootFromScript',
    'Test-SafeRegularFile',
    'Resolve-AgentNodeTarget',
    'Get-HubSecurityWarnings'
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

# 1. Repo root resolved 3 levels up from packaging/agent_mesh/windows regardless of CWD
$resolvedRoot = Resolve-RepoRootFromScript -ScriptDir '{script_dir_esc}'
$expectedRoot = [IO.Path]::GetFullPath('{root_esc}').TrimEnd('\\')
if (-not [string]::Equals($resolvedRoot, $expectedRoot, [StringComparison]::OrdinalIgnoreCase)) {{
    throw "wrong repo root: got '$resolvedRoot', expected '$expectedRoot'"
}}

# 2. Target resolution finds scripts/agent_node.py even when invoked from an unrelated CWD
Push-Location '{tmp_esc}'
try {{
    $t = Resolve-AgentNodeTarget -ExplicitBinary '' -ScriptDir '{script_dir_esc}' -WorkingDir '{tmp_esc}'
    if (-not $t) {{ throw 'failed to resolve target from unrelated CWD' }}
    if ($t.Kind -eq 'python') {{
        $expectedPy = [IO.Path]::GetFullPath((Join-Path $expectedRoot 'scripts\\agent_node.py'))
        if (-not [string]::Equals($t.Path, $expectedPy, [StringComparison]::OrdinalIgnoreCase)) {{
            throw "wrong python fallback path: $($t.Path) vs $expectedPy"
        }}
    }}
}} finally {{
    Pop-Location
}}

# 3. Missing explicit binary fails closed (returns $null rather than silently falling back or looping)
$missing = Resolve-AgentNodeTarget -ExplicitBinary (Join-Path '{tmp_esc}' 'does-not-exist.exe') -ScriptDir '{script_dir_esc}' -WorkingDir '{tmp_esc}'
if ($null -ne $missing) {{ throw 'missing explicit binary must fail closed' }}

# 4. Reparse-point / NTFS junction binary path is refused
$realDir = Join-Path '{tmp_esc}' 'realbin'
New-Item -ItemType Directory -Path $realDir | Out-Null
$realExe = Join-Path $realDir 'agent-mesh.exe'
Set-Content -LiteralPath $realExe -Value 'stub' -Encoding Ascii
$juncDir = Join-Path '{tmp_esc}' 'juncbin'
& cmd.exe /c mklink /J $juncDir $realDir | Out-Null
if ($LASTEXITCODE -ne 0) {{ throw 'mklink /J failed' }}
$viaJunc = Join-Path $juncDir 'agent-mesh.exe'
if (Test-SafeRegularFile -FilePath $viaJunc) {{ throw 'binary under NTFS junction accepted' }}
$juncRes = Resolve-AgentNodeTarget -ExplicitBinary $viaJunc -ScriptDir '{script_dir_esc}' -WorkingDir '{tmp_esc}'
if ($null -ne $juncRes) {{ throw 'explicit binary under NTFS junction was not rejected' }}
& cmd.exe /c rmdir $juncDir | Out-Null

# 5. Hub security warnings match macOS/Linux rules (silent on loopback, warns on remote ws://, no cleartext warning on wss://)
$wLoop = @(Get-HubSecurityWarnings -HubUrl 'ws://127.0.0.1:8088/ws' -HasToken $false)
if ($wLoop.Count -ne 0) {{ throw ("loopback should emit 0 warnings, got: " + ($wLoop -join '; ')) }}
$wLoop6 = @(Get-HubSecurityWarnings -HubUrl 'ws://[::1]:8088/ws' -HasToken $false)
if ($wLoop6.Count -ne 0) {{ throw ("IPv6 loopback should emit 0 warnings, got: " + ($wLoop6 -join '; ')) }}
$wWssTok = @(Get-HubSecurityWarnings -HubUrl 'wss://hub.example.org/ws' -HasToken $true)
if ($wWssTok.Count -ne 0) {{ throw ("wss with token should emit 0 warnings, got: " + ($wWssTok -join '; ')) }}
$wWssNoTok = @(Get-HubSecurityWarnings -HubUrl 'wss://hub.example.org/ws' -HasToken $false)
if ($wWssNoTok.Count -ne 1 -or $wWssNoTok[0] -notmatch 'OXIDE_MESH_TOKEN') {{
    throw ("wss without token should emit only token warning, got: " + ($wWssNoTok -join '; '))
}}
$wRemoteWs = @(Get-HubSecurityWarnings -HubUrl 'ws://192.168.1.50:8088/ws' -HasToken $false)
if ($wRemoteWs.Count -ne 2 -or -not ($wRemoteWs -join ' ' -match 'OXIDE_MESH_TOKEN') -or -not ($wRemoteWs -join ' ' -match 'not encrypted')) {{
    throw ("remote ws without token should emit token + cleartext warnings, got: " + ($wRemoteWs -join '; '))
}}

Write-Output 'RUNNER_HELPERS_PASS'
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
            self.assertIn("RUNNER_HELPERS_PASS", res.stdout)

            # 6. Live CLI fail-closed check: nonexistent -BinaryPath exits non-zero immediately without looping
            bad_cli = subprocess.run(
                [
                    "powershell",
                    "-NoProfile",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(PS1_PATH),
                    "-BinaryPath",
                    os.path.join(tmp, "missing-agent-mesh.exe"),
                ],
                cwd=tmp,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=15,
            )
            self.assertNotEqual(bad_cli.returncode, 0, bad_cli.stdout)
            self.assertIn("missing-agent-mesh.exe", bad_cli.stdout)


if __name__ == "__main__":
    unittest.main(verbosity=2)
