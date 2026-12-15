<#
.SYNOPSIS
    OxideSwarm Agent Node Runner for Windows (PowerShell)
.DESCRIPTION
    Launches an OxideSwarm Agent Node on Windows 10/11 or Windows Server.
    Connects outbound to the OxideRelay Hub via WebSocket (ws:// or wss://).
    Prioritizes native Rust binary ('agent-mesh.exe') with automatic fallback to Python client.
.PARAMETER Hub
    WebSocket URL of the OxideRelay Hub (default: ws://127.0.0.1:8088/ws)
.PARAMETER NodeId
    Unique identifier for this node (default: node-windows-<hostname>)
.PARAMETER BinaryPath
    Explicit path to executable. If omitted, searches working directory and repository target directories.
.PARAMETER NoShell
    Disable arbitrary shell_exec execution on this node (passes --no-shell). Also enabled by
    setting the environment variable OXIDE_MESH_NO_SHELL=1, like the .cmd and macOS launchers.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $false)]
    [string]$Hub = "ws://127.0.0.1:8088/ws",

    [Parameter(Mandatory = $false)]
    [string]$NodeId = "",

    [Parameter(Mandatory = $false)]
    [string]$BinaryPath = "",

    [Parameter(Mandatory = $false)]
    [switch]$NoShell
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Continue"

function Resolve-RepoRootFromScript {
    param([string]$ScriptDir)
    if ([string]::IsNullOrWhiteSpace($ScriptDir)) {
        return ""
    }
    try {
        # packaging\agent_mesh\windows -> three levels up to repository root
        $full = [IO.Path]::GetFullPath((Join-Path $ScriptDir "..\..\..")).TrimEnd('\')
        return $full
    } catch {
        return ""
    }
}

function Test-SafeRegularFile {
    param([string]$FilePath)
    if ([string]::IsNullOrWhiteSpace($FilePath) -or $FilePath -match '[\x00-\x1F]') {
        return $false
    }
    try {
        $full = [IO.Path]::GetFullPath($FilePath).TrimEnd('\')
        $root = [IO.Path]::GetPathRoot($full).TrimEnd('\')
    } catch {
        return $false
    }
    if (-not (Test-Path -LiteralPath $full)) {
        return $false
    }
    $anc = [IO.Path]::GetDirectoryName($full)
    while (-not [string]::IsNullOrEmpty($anc)) {
        $ancNorm = $anc.TrimEnd('\')
        if ([string]::Equals($ancNorm, $root, [StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        try {
            $ancAttrs = [IO.File]::GetAttributes($ancNorm)
        } catch {
            return $false
        }
        if (($ancAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            return $false
        }
        $nextAnc = [IO.Path]::GetDirectoryName($ancNorm)
        if ([string]::Equals($nextAnc, $ancNorm, [StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $anc = $nextAnc
    }
    try {
        $attrs = [IO.File]::GetAttributes($full)
    } catch {
        return $false
    }
    if (($attrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        return $false
    }
    if (($attrs -band [IO.FileAttributes]::Directory) -ne 0) {
        return $false
    }
    return $true
}

function Resolve-AgentNodeTarget {
    param(
        [string]$ExplicitBinary,
        [string]$ScriptDir,
        [string]$WorkingDir
    )
    if (-not [string]::IsNullOrWhiteSpace($ExplicitBinary)) {
        if (Test-SafeRegularFile -FilePath $ExplicitBinary) {
            return [PSCustomObject]@{
                Kind = 'native'
                Path = [IO.Path]::GetFullPath($ExplicitBinary)
            }
        }
        return $null
    }

    $repoRoot = Resolve-RepoRootFromScript -ScriptDir $ScriptDir
    $roots = New-Object 'System.Collections.Generic.List[string]'
    if (-not [string]::IsNullOrWhiteSpace($WorkingDir)) {
        $roots.Add($WorkingDir)
    }
    if (-not [string]::IsNullOrWhiteSpace($repoRoot) -and ($roots -notcontains $repoRoot)) {
        $roots.Add($repoRoot)
    }

    foreach ($r in $roots) {
        foreach ($rel in @('target\release\agent-mesh.exe', 'target\debug\agent-mesh.exe')) {
            $cand = Join-Path $r $rel
            if (Test-SafeRegularFile -FilePath $cand) {
                return [PSCustomObject]@{
                    Kind = 'native'
                    Path = [IO.Path]::GetFullPath($cand)
                }
            }
        }
    }

    foreach ($r in $roots) {
        $pyCand = Join-Path $r 'scripts\agent_node.py'
        if (Test-SafeRegularFile -FilePath $pyCand) {
            return [PSCustomObject]@{
                Kind = 'python'
                Path = [IO.Path]::GetFullPath($pyCand)
            }
        }
    }

    return $null
}

function Get-HubSecurityWarnings {
    param(
        [string]$HubUrl,
        [bool]$HasToken
    )
    $warnings = New-Object 'System.Collections.Generic.List[string]'
    if ([string]::IsNullOrWhiteSpace($HubUrl)) {
        return @($warnings)
    }
    $trimmed = $HubUrl.Trim()
    $isLoopback = ($trimmed -match '^(?i)wss?://(127\.0\.0\.1|localhost|\[::1\])(?::[0-9]+)?(?:/|$)')
    if (-not $isLoopback) {
        if (-not $HasToken) {
            $warnings.Add("[WARN] OXIDE_MESH_TOKEN is not set: a hub bound beyond localhost will reject this node (`$env:OXIDE_MESH_TOKEN = '<hub token>').")
        }
        if ($trimmed -match '^(?i)ws://') {
            $warnings.Add("[WARN] ws:// is not encrypted: the token and every command cross the network in clear text. Use wss:// behind a TLS proxy or a VPN/SSH tunnel.")
        }
    }
    return @($warnings)
}

if ([string]::IsNullOrWhiteSpace($NodeId)) {
    $hostRaw = if (-not [string]::IsNullOrWhiteSpace($env:COMPUTERNAME)) { $env:COMPUTERNAME } else { [System.Net.Dns]::GetHostName() }
    $NodeId = "node-windows-" + $hostRaw.ToLowerInvariant()
}

# --no-shell: from -NoShell or OXIDE_MESH_NO_SHELL=1 (same variable as the .cmd and macOS launchers).
$NoShellArgs = @()
if ($NoShell -or $env:OXIDE_MESH_NO_SHELL -eq "1") {
    $NoShellArgs = @("--no-shell")
}

Write-Host "========================================================" -ForegroundColor Cyan
Write-Host "   OxideSwarm Windows Agent Node Runner                " -ForegroundColor Cyan
Write-Host "========================================================" -ForegroundColor Cyan
Write-Host "Node ID:  $NodeId" -ForegroundColor Yellow
Write-Host "Hub URL:  $Hub" -ForegroundColor Yellow
Write-Host "Platform: Windows ($([System.Environment]::OSVersion.VersionString))" -ForegroundColor Gray
if ($NoShellArgs.Count -gt 0) {
    Write-Host "Shell:    disabled (--no-shell active)" -ForegroundColor Gray
}
$hasToken = -not [string]::IsNullOrWhiteSpace($env:OXIDE_MESH_TOKEN)
foreach ($w in @(Get-HubSecurityWarnings -HubUrl $Hub -HasToken $hasToken)) {
    Write-Host $w -ForegroundColor Yellow
}
Write-Host ""

# 1. Resolve Native Binary or Safe Python Fallback (fail closed instead of looping on missing path)
$target = Resolve-AgentNodeTarget -ExplicitBinary $BinaryPath -ScriptDir $PSScriptRoot -WorkingDir (Get-Location).Path
if ($null -eq $target) {
    if (-not [string]::IsNullOrWhiteSpace($BinaryPath)) {
        [Console]::Error.WriteLine("ERROR: Explicit -BinaryPath '$BinaryPath' was not found or is not a safe regular file (symlinks/reparse points are refused).")
    } else {
        [Console]::Error.WriteLine("ERROR: Could not locate a safe agent-mesh.exe binary or scripts\agent_node.py fallback under the working directory or repository root.")
    }
    exit 1
}

# 2. Execution Loop with Auto-Restart
while ($true) {
    if ($target.Kind -eq 'native') {
        Write-Host "[INFO] Starting native agent: $($target.Path) node --hub $Hub --id $NodeId --platform windows $NoShellArgs" -ForegroundColor Green
        try {
            & $target.Path node --hub $Hub --id $NodeId --platform windows @NoShellArgs
        } catch {
            Write-Warning "Agent process exited: $_"
        }
    } else {
        Write-Host "[INFO] Native binary not found. Launching Python agent node fallback ($($target.Path))..." -ForegroundColor Green
        try {
            & python $target.Path --hub $Hub --id $NodeId --platform windows @NoShellArgs
        } catch {
            Write-Warning "Python agent terminated: $_"
        }
    }

    Write-Host "[WARN] Node disconnected. Reconnecting in 3 seconds (Ctrl+C to abort)..." -ForegroundColor Yellow
    Start-Sleep -Seconds 3
}
