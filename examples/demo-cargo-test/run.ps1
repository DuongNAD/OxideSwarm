# OxideSwarm DEMO-5: Run `cargo test` on a second machine (PowerShell twin of run.sh).
# Uses only existing `oxideswarm` commands; never prints secrets, tickets, or join tokens.
# Pure ASCII + CRLF for Windows PowerShell 5.1 compatibility.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Write-Usage {
    @'
Usage: run.ps1 [--master <ADDR_OR_TICKET>] [--workspace <NAME>] [--compare]
               [--isolation <off|fs>] [--os <macos|windows|linux>] [--worker <NAME>]
               [--env <KEY=VAL>] [--bin <PATH>] [-h|--help] [-- <cargo test args...>]

Checks cluster health with `oxideswarm doctor`, syncs the current directory to a
persistent workspace on a worker with `tool:cargo`, runs `cargo test` twice (cold
and warm), optionally runs a local baseline (`--compare`), and prints a 5-line summary.

Options:
  --master, -Master <ADDR>         Master address or P2P ticket (default: saved config)
  --workspace, -Workspace <NAME>   Workspace name (default: demo-<folder>, lowercase)
  --compare, -Compare              Also run local `cargo test` as a baseline
  --isolation, -Isolation <LEVEL>  Require worker isolation: off or fs
                                   (auto-passes --env CARGO_HOME=.cargo-home when --os is
                                   macos or linux unless CARGO_HOME is already set via --env;
                                   a Windows worker with --isolation fs rejects a relative CARGO_HOME)
  --os, -Os <OS>                   Require worker OS: macos, windows, or linux
  --worker, -Worker <NAME>         Pin to a specific worker name or UUID
  --env, -Env <KEY=VAL>            Pass an environment variable to the remote task (repeatable)
  --bin, -Bin <PATH>               Path to oxideswarm binary (default: OXIDESWARM_BIN or PATH)
  -h, --help, -Help                Show this help message and exit
  -- <args...>                     Arguments passed to `cargo test` (or `cargo ...`)

Environment:
  OXIDESWARM_BIN                   Path to oxideswarm binary (default: oxideswarm on PATH)
'@ | Write-Output
}

function Fail-Demo([string]$Message, [int]$Code = 1) {
    [Console]::Error.WriteLine(('error: ' + $Message))
    exit $Code
}

$Master = ''
$Workspace = ''
$Compare = $false
$Isolation = ''
$TargetOs = ''
$WorkerPin = ''
$BinOverride = ''
$ExtraEnvs = New-Object 'System.Collections.Generic.List[string]'
$HasCargoHomeEnv = $false
$ExtraArgs = New-Object 'System.Collections.Generic.List[string]'

function Add-EnvPair([string]$Pair) {
    $eqIdx = $Pair.IndexOf('=')
    if ($eqIdx -le 0) {
        Fail-Demo "invalid --env '$Pair' (expected KEY=VAL with non-empty KEY)" 2
    }
    $key = $Pair.Substring(0, $eqIdx)
    if ($key -ceq 'CARGO_HOME') {
        $script:HasCargoHomeEnv = $true
    }
    $script:ExtraEnvs.Add($Pair)
}

$i = 0
while ($i -lt $args.Count) {
    $arg = [string]$args[$i]
    if ($arg -eq '--') {
        for ($j = $i + 1; $j -lt $args.Count; $j++) {
            $ExtraArgs.Add([string]$args[$j])
        }
        break
    } elseif ($arg -eq '--master' -or $arg -eq '-Master') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value" 2 }
        $Master = [string]$args[$i + 1]
        $i += 2
    } elseif ($arg -match '^--master=(.*)$') {
        $Master = $Matches[1]
        if ([string]::IsNullOrWhiteSpace($Master)) { Fail-Demo '--master requires a value' 2 }
        $i += 1
    } elseif ($arg -eq '--workspace' -or $arg -eq '-Workspace') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value" 2 }
        $Workspace = [string]$args[$i + 1]
        $i += 2
    } elseif ($arg -match '^--workspace=(.*)$') {
        $Workspace = $Matches[1]
        if ([string]::IsNullOrWhiteSpace($Workspace)) { Fail-Demo '--workspace requires a value' 2 }
        $i += 1
    } elseif ($arg -eq '--compare' -or $arg -eq '-Compare') {
        $Compare = $true
        $i += 1
    } elseif ($arg -eq '--isolation' -or $arg -eq '-Isolation') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value (off or fs)" 2 }
        $Isolation = [string]$args[$i + 1]
        $i += 2
    } elseif ($arg -match '^--isolation=(.*)$') {
        $Isolation = $Matches[1]
        $i += 1
    } elseif ($arg -eq '--os' -or $arg -eq '-Os') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value (macos, windows, or linux)" 2 }
        $TargetOs = [string]$args[$i + 1]
        $i += 2
    } elseif ($arg -match '^--os=(.*)$') {
        $TargetOs = $Matches[1]
        $i += 1
    } elseif ($arg -eq '--worker' -or $arg -eq '-Worker') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value" 2 }
        $WorkerPin = [string]$args[$i + 1]
        $i += 2
    } elseif ($arg -match '^--worker=(.*)$') {
        $WorkerPin = $Matches[1]
        $i += 1
    } elseif ($arg -eq '--env' -or $arg -eq '-Env') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value (KEY=VAL)" 2 }
        Add-EnvPair ([string]$args[$i + 1])
        $i += 2
    } elseif ($arg -match '^--env=(.*)$') {
        Add-EnvPair $Matches[1]
        $i += 1
    } elseif ($arg -eq '--bin' -or $arg -eq '-Bin') {
        if ($i + 1 -ge $args.Count) { Fail-Demo "$arg requires a value" 2 }
        $BinOverride = [string]$args[$i + 1]
        $i += 2
    } elseif ($arg -match '^--bin=(.*)$') {
        $BinOverride = $Matches[1]
        if ([string]::IsNullOrWhiteSpace($BinOverride)) { Fail-Demo '--bin requires a value' 2 }
        $i += 1
    } elseif ($arg -eq '-h' -or $arg -eq '--help' -or $arg -eq '-Help') {
        Write-Usage
        exit 0
    } else {
        [Console]::Error.WriteLine("error: unknown argument: $arg")
        Write-Usage | ForEach-Object { [Console]::Error.WriteLine($_) }
        exit 2
    }
}

if (-not (Test-Path -LiteralPath 'Cargo.toml' -PathType Leaf)) {
    Fail-Demo "Cargo.toml not found in $((Get-Location).Path). Run this script from a Rust project root." 1
}

if ([string]::IsNullOrWhiteSpace($Workspace)) {
    $leaf = Split-Path -Leaf (Get-Location).Path
    $sanitized = ($leaf.ToLowerInvariant() -replace '[^a-z0-9._-]', '-') -replace '^[._-]+', '' -replace '[._-]+$', ''
    if ([string]::IsNullOrWhiteSpace($sanitized)) { $sanitized = 'project' }
    $Workspace = 'demo-' + $sanitized
    if ($Workspace.Length -gt 64) { $Workspace = $Workspace.Substring(0, 64).TrimEnd('.', '-', '_') }
}
if ($Workspace -cnotmatch '^[a-z0-9][a-z0-9._-]{0,63}$' -or $Workspace.EndsWith('.')) {
    Fail-Demo "invalid workspace name '$Workspace' (use lowercase [a-z0-9][a-z0-9._-]{0,63})" 2
}
if (-not [string]::IsNullOrWhiteSpace($Isolation) -and $Isolation -notin @('off', 'fs')) {
    Fail-Demo "invalid --isolation '$Isolation' (expected off or fs)" 2
}
if (-not [string]::IsNullOrWhiteSpace($TargetOs) -and $TargetOs -notin @('macos', 'windows', 'linux')) {
    Fail-Demo "invalid --os '$TargetOs' (expected macos, windows, or linux)" 2
}

$OxBin = if (-not [string]::IsNullOrWhiteSpace($BinOverride)) {
    $BinOverride
} elseif (-not [string]::IsNullOrWhiteSpace($env:OXIDESWARM_BIN)) {
    $env:OXIDESWARM_BIN
} else {
    'oxideswarm'
}
if (-not (Get-Command $OxBin -ErrorAction SilentlyContinue)) {
    Fail-Demo "could not find '$OxBin' on PATH (install with scripts\install.ps1, pass --bin, or set OXIDESWARM_BIN)" 1
}

function Invoke-NativeCapture([string]$Exe, [string[]]$CmdArgs) {
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $sw = [Diagnostics.Stopwatch]::StartNew()
    try {
        $rawOut = @(& $Exe @CmdArgs 2>&1 | ForEach-Object { "$_" })
        $rc = $LASTEXITCODE
    } finally {
        $sw.Stop()
        $ErrorActionPreference = $prevEap
    }
    return [pscustomobject]@{
        ExitCode = $rc
        Seconds  = $sw.Elapsed.TotalSeconds
        Lines    = $rawOut
    }
}

function Parse-SyncedBytes([string[]]$Lines) {
    foreach ($line in $Lines) {
        if ($line -match 'sent\s+\d+\s+of\s+\d+\s+blobs\s+\(([^)]+)\)') {
            return $Matches[1]
        }
    }
    return 'unknown'
}

function Parse-WorkerName([string[]]$Lines) {
    foreach ($line in $Lines) {
        if ($line -match '^Worker:\s*(.+)$') {
            return $Matches[1].Trim()
        }
    }
    return 'unknown'
}

function Parse-ExecMs([string[]]$Lines) {
    foreach ($line in $Lines) {
        if ($line -match '^Execution Time:\s*(\d+)\s*ms') {
            return [int64]$Matches[1]
        }
    }
    return $null
}

$masterArgs = @()
if (-not [string]::IsNullOrWhiteSpace($Master)) {
    $masterArgs = @('--master', $Master)
}

Write-Output '[1/4] Checking cluster health (oxideswarm doctor)...'
$doc = Invoke-NativeCapture $OxBin (@('doctor') + $masterArgs)
if ($doc.ExitCode -ne 0) {
    $doc.Lines | ForEach-Object { [Console]::Error.WriteLine($_) }
    Fail-Demo "oxideswarm doctor failed (exit $($doc.ExitCode)); start master + worker --workspaces first" $doc.ExitCode
}

$wkRes = Invoke-NativeCapture $OxBin (@('workers', '--json') + $masterArgs)
if ($wkRes.ExitCode -eq 0) {
    $wkText = ($wkRes.Lines -join "`n")
    if ($wkText -notmatch 'tool:cargo' -or $wkText -notmatch 'feat:workspaces') {
        Write-Output 'Note: no connected worker advertises both tool:cargo and feat:workspaces yet; submit may wait.'
    }
}

$remoteCmd = @('cargo', 'test')
if ($ExtraArgs.Count -gt 0) {
    if ($ExtraArgs[0] -ceq 'cargo') {
        $remoteCmd = @($ExtraArgs.ToArray())
    } else {
        $remoteCmd = @('cargo', 'test') + @($ExtraArgs.ToArray())
    }
}

$submitArgs = @('submit') + $masterArgs + @('--workspace', $Workspace, '--require-tool', 'cargo')
if ($Isolation -eq 'fs') {
    $submitArgs += @('--require-isolation', 'fs')
    if (-not $HasCargoHomeEnv -and ($TargetOs -eq 'macos' -or $TargetOs -eq 'linux')) {
        $submitArgs += @('--env', 'CARGO_HOME=.cargo-home')
    }
}
foreach ($envPair in $ExtraEnvs) {
    $submitArgs += @('--env', $envPair)
}
if (-not [string]::IsNullOrWhiteSpace($TargetOs)) {
    $submitArgs += @('--os', $TargetOs)
}
if (-not [string]::IsNullOrWhiteSpace($WorkerPin)) {
    $submitArgs += @('--worker', $WorkerPin)
}
$submitArgs += @('--wait', '--') + $remoteCmd

Write-Output ("[2/4] First run (cold) in workspace '$Workspace': " + ($remoteCmd -join ' '))
$cold = Invoke-NativeCapture $OxBin $submitArgs
if ($cold.ExitCode -ne 0) {
    $cold.Lines | ForEach-Object { [Console]::Error.WriteLine($_) }
    Fail-Demo "first remote run failed (exit $($cold.ExitCode))" $cold.ExitCode
}
$workerLabel = Parse-WorkerName $cold.Lines
$coldBytes = Parse-SyncedBytes $cold.Lines
$coldExecMs = Parse-ExecMs $cold.Lines

Write-Output ("[3/4] Second run (warm) in workspace '$Workspace': " + ($remoteCmd -join ' '))
$warm = Invoke-NativeCapture $OxBin $submitArgs
if ($warm.ExitCode -ne 0) {
    $warm.Lines | ForEach-Object { [Console]::Error.WriteLine($_) }
    Fail-Demo "second remote run failed (exit $($warm.ExitCode))" $warm.ExitCode
}
$warmBytes = Parse-SyncedBytes $warm.Lines
$warmExecMs = Parse-ExecMs $warm.Lines

$localText = 'skipped (pass --compare to measure)'
if ($Compare) {
    Write-Output ('[4/4] Running local baseline: ' + ($remoteCmd -join ' '))
    $localExe = $remoteCmd[0]
    $localRest = if ($remoteCmd.Count -gt 1) { @($remoteCmd[1..($remoteCmd.Count - 1)]) } else { @() }
    $loc = Invoke-NativeCapture $localExe $localRest
    if ($loc.ExitCode -ne 0) {
        $loc.Lines | ForEach-Object { [Console]::Error.WriteLine($_) }
        Fail-Demo "local baseline failed (exit $($loc.ExitCode))" $loc.ExitCode
    }
    $localText = ('{0:N2} s' -f $loc.Seconds)
} else {
    Write-Output '[4/4] Skipping local baseline (pass --compare to measure).'
}

$coldSummary = if ($null -ne $coldExecMs) {
    ('{0:N2} s (remote exec {1:N2} s)' -f $cold.Seconds, ($coldExecMs / 1000.0))
} else {
    ('{0:N2} s (cold)' -f $cold.Seconds)
}
$warmSummary = if ($null -ne $warmExecMs) {
    ('{0:N2} s (remote exec {1:N2} s)' -f $warm.Seconds, ($warmExecMs / 1000.0))
} else {
    ('{0:N2} s (warm)' -f $warm.Seconds)
}

Write-Output ''
Write-Output '=== OxideSwarm cargo test summary ==='
Write-Output ("Worker:         {0}" -f $workerLabel)
Write-Output ("First run:      {0}" -f $coldSummary)
Write-Output ("Second run:     {0}" -f $warmSummary)
Write-Output ("Local baseline: {0}" -f $localText)
Write-Output ("Bytes synced:   {0} (cold) -> {1} (warm)" -f $coldBytes, $warmBytes)
