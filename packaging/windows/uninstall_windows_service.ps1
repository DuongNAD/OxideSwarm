<#
.SYNOPSIS
    Uninstalls and deregisters the OxideSwarm Windows Background Service.

.DESCRIPTION
    Stops the OxideSwarmWorker service, cleanly removes it from Windows Service
    Control Manager (SCM), removes wrapper and binary files, and optionally purges
    all logs, configuration, and data sandboxes. Refuses symlinks, NTFS junctions,
    reparse points, protected OS roots, and wildcard path expansion before deletion.

.PARAMETER ServiceName
    SCM service identifier name. Default: "OxideSwarmWorker"

.PARAMETER InstallDir
    Target installation directory. Default: "C:\Program Files\OxideSwarm"

.PARAMETER LogDir
    Directory where log files are stored. Default: "C:\ProgramData\OxideSwarm\logs"

.PARAMETER DataDir
    Directory where sandbox data is stored. Default: "C:\ProgramData\OxideSwarm\data"

.PARAMETER ConfigPath
    Path to configuration file. Default: "C:\ProgramData\OxideSwarm\rusty-grid.toml"

.PARAMETER PurgeData
    If specified, deletes all log files, configuration files, and data directories.
    If omitted, logs and configurations are safely preserved.

.PARAMETER Force
    Forcefully terminates worker processes started from InstallDir if the service
    fails to stop gracefully.

.PARAMETER NoElevate
    Do not attempt automatic elevation if running without Administrator privileges.

.EXAMPLE
    .\uninstall_windows_service.ps1
    .\uninstall_windows_service.ps1 -PurgeData -Force
#>

[CmdletBinding()]
param (
    [Parameter()]
    [string]$ServiceName = "OxideSwarmWorker",

    [Parameter()]
    [string]$InstallDir = "C:\Program Files\OxideSwarm",

    [Parameter()]
    [string]$LogDir = "C:\ProgramData\OxideSwarm\logs",

    [Parameter()]
    [string]$DataDir = "C:\ProgramData\OxideSwarm\data",

    [Parameter()]
    [string]$ConfigPath = "C:\ProgramData\OxideSwarm\rusty-grid.toml",

    [Parameter()]
    [switch]$PurgeData,

    [Parameter()]
    [switch]$Force,

    [Parameter()]
    [switch]$NoElevate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# ==============================================================================
# 0. Security & Path Safety Helpers (pure/testable without elevation)
# ==============================================================================
function Test-ValidServiceName {
    param([string]$Name)
    if ([string]::IsNullOrWhiteSpace($Name)) { return $false }
    if ($Name.Length -gt 256) { return $false }
    if ($Name.Contains('..')) { return $false }
    return ($Name -match '^[A-Za-z0-9._-]+$')
}

function Format-ElevatedArgumentList {
    param(
        [Parameter(Mandatory = $true)]
        [string]$ScriptPath,
        [Parameter(Mandatory = $true)]
        [hashtable]$BoundParams
    )
    if ([string]::IsNullOrWhiteSpace($ScriptPath) -or $ScriptPath -match '[\x00-\x1F"]') {
        throw "Refusing unsafe script path for elevation"
    }
    $cleanScript = $ScriptPath.TrimEnd('\')
    $parts = New-Object 'System.Collections.Generic.List[string]'
    $parts.Add('-NoProfile')
    $parts.Add('-ExecutionPolicy')
    $parts.Add('Bypass')
    $parts.Add('-File')
    $parts.Add(('"' + $cleanScript + '"'))

    foreach ($key in ($BoundParams.Keys | Sort-Object)) {
        if ($key -notmatch '^[A-Za-z][A-Za-z0-9_]*$') {
            throw "Refusing unsafe parameter name for elevation: $key"
        }
        $val = $BoundParams[$key]
        if ($val -is [System.Management.Automation.SwitchParameter]) {
            if ($val.IsPresent) {
                $parts.Add('-' + $key)
            }
        } else {
            $valStr = [string]$val
            if ($valStr -match '[\x00-\x1F"]') {
                throw "Refusing parameter -$key containing control characters or embedded double quotes"
            }
            $valStr = $valStr.TrimEnd('\')
            $parts.Add('-' + $key)
            $parts.Add(('"' + $valStr + '"'))
        }
    }
    return ($parts -join ' ')
}

function Test-PathUnderDirectory {
    param(
        [string]$CandidatePath,
        [string]$ParentDir
    )
    if ([string]::IsNullOrWhiteSpace($CandidatePath) -or [string]::IsNullOrWhiteSpace($ParentDir)) {
        return $false
    }
    if ($CandidatePath -match '[\x00-\x1F]' -or $ParentDir -match '[\x00-\x1F]') {
        return $false
    }
    try {
        if (-not [IO.Path]::IsPathRooted($CandidatePath) -or -not [IO.Path]::IsPathRooted($ParentDir)) {
            return $false
        }
        $candFull = [IO.Path]::GetFullPath($CandidatePath).TrimEnd('\')
        $parentFull = [IO.Path]::GetFullPath($ParentDir).TrimEnd('\')
    } catch {
        return $false
    }
    if ([string]::Equals($candFull, $parentFull, [StringComparison]::OrdinalIgnoreCase)) {
        return $true
    }
    $prefix = $parentFull + '\'
    return $candFull.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
}

function Test-ExecutableUnderInstallDir {
    param(
        [string]$ExecutablePath,
        [string]$InstallDir
    )
    if ([string]::IsNullOrWhiteSpace($ExecutablePath) -or [string]::IsNullOrWhiteSpace($InstallDir)) {
        return $false
    }
    try {
        if (-not [IO.Path]::IsPathRooted($ExecutablePath) -or -not [IO.Path]::IsPathRooted($InstallDir)) {
            return $false
        }
        $exeFull = [IO.Path]::GetFullPath($ExecutablePath).TrimEnd('\')
        $dirFull = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
    } catch {
        return $false
    }
    $prefix = $dirFull + '\'
    return $exeFull.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)
}

function Get-UninstallDeleteSafetyError {
    param([string]$TargetPath)
    if ([string]::IsNullOrWhiteSpace($TargetPath)) {
        return "target path is empty"
    }
    if ($TargetPath -match '[\x00-\x1F]') {
        return "target path contains control characters"
    }
    if (-not [IO.Path]::IsPathRooted($TargetPath)) {
        return "target path must be an absolute path: $TargetPath"
    }
    try {
        $full = [IO.Path]::GetFullPath($TargetPath)
        $root = [IO.Path]::GetPathRoot($full)
    } catch {
        return "target path cannot be normalized ($TargetPath): $($_.Exception.Message)"
    }
    if ([string]::IsNullOrEmpty($root)) {
        return "target path has no root: $TargetPath"
    }
    $normFull = $full.TrimEnd('\')
    $normRoot = $root.TrimEnd('\')
    if ([string]::Equals($normFull, $normRoot, [StringComparison]::OrdinalIgnoreCase)) {
        return "refusing to delete drive or share root: $full"
    }

    $protected = New-Object 'System.Collections.Generic.List[string]'
    foreach ($envVal in @(
        $env:SystemRoot,
        $env:ProgramFiles,
        ${env:ProgramFiles(x86)},
        $env:ProgramData,
        $env:USERPROFILE
    )) {
        if (-not [string]::IsNullOrWhiteSpace($envVal)) {
            try { $protected.Add([IO.Path]::GetFullPath($envVal).TrimEnd('\')) } catch {}
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($env:SystemDrive)) {
        $protected.Add(($env:SystemDrive.TrimEnd('\') + '\Users'))
    }
    foreach ($p in $protected) {
        if ([string]::Equals($normFull, $p, [StringComparison]::OrdinalIgnoreCase)) {
            return "refusing to delete protected system directory: $normFull"
        }
    }
    if (-not [string]::IsNullOrWhiteSpace($env:SystemRoot)) {
        try {
            $sysRoot = [IO.Path]::GetFullPath($env:SystemRoot).TrimEnd('\')
            if ($sysRoot.StartsWith(($normFull + '\'), [StringComparison]::OrdinalIgnoreCase)) {
                return "refusing to delete ancestor of SystemRoot: $normFull"
            }
        } catch {}
    }

    # Walk existing ancestors (excluding drive root) to refuse any symlink/junction traversal.
    $anc = [IO.Path]::GetDirectoryName($normFull)
    while (-not [string]::IsNullOrEmpty($anc)) {
        $ancNorm = $anc.TrimEnd('\')
        if ([string]::Equals($ancNorm, $normRoot, [StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        if (Test-Path -LiteralPath $ancNorm) {
            try {
                $ancAttrs = [IO.File]::GetAttributes($ancNorm)
            } catch {
                return "cannot inspect ancestor '$ancNorm': $($_.Exception.Message)"
            }
            if (($ancAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                return "refusing deletion under symlink or reparse-point ancestor: $ancNorm"
            }
        }
        $nextAnc = [IO.Path]::GetDirectoryName($ancNorm)
        if ([string]::Equals($nextAnc, $ancNorm, [StringComparison]::OrdinalIgnoreCase)) {
            break
        }
        $anc = $nextAnc
    }

    if (-not (Test-Path -LiteralPath $normFull)) {
        return $null
    }

    try {
        $targetAttrs = [IO.File]::GetAttributes($normFull)
    } catch {
        return "cannot inspect target '$normFull': $($_.Exception.Message)"
    }
    if (($targetAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        return "refusing to delete symlink or reparse point: $normFull"
    }

    if (($targetAttrs -band [IO.FileAttributes]::Directory) -ne 0) {
        # Iterative walk that inspects FileAttributes BEFORE descending, avoiding PS 5.1 junction traversal.
        $stack = New-Object 'System.Collections.Generic.Stack[string]'
        $stack.Push($normFull)
        while ($stack.Count -gt 0) {
            $dir = $stack.Pop()
            try {
                $entries = [IO.Directory]::EnumerateFileSystemEntries($dir)
            } catch {
                return "cannot enumerate directory '$dir': $($_.Exception.Message)"
            }
            foreach ($entry in $entries) {
                try {
                    $eAttrs = [IO.File]::GetAttributes($entry)
                } catch {
                    return "cannot inspect entry '$entry': $($_.Exception.Message)"
                }
                if (($eAttrs -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
                    return "refusing to delete directory containing symlink or reparse point: $entry"
                }
                if (($eAttrs -band [IO.FileAttributes]::Directory) -ne 0) {
                    $stack.Push($entry)
                }
            }
        }
    }

    return $null
}

function Remove-SafeManagedTree {
    param(
        [Parameter(Mandatory = $true)]
        [string]$TargetPath,
        [string]$Label = "directory"
    )
    $safetyErr = Get-UninstallDeleteSafetyError -TargetPath $TargetPath
    if ($safetyErr) {
        Write-Warning "Skipping removal of $Label '$TargetPath': $safetyErr"
        return $false
    }
    if (-not (Test-Path -LiteralPath $TargetPath)) {
        return $true
    }
    try {
        Remove-Item -LiteralPath $TargetPath -Recurse -Force -ErrorAction Stop
        return $true
    } catch {
        Write-Warning "Could not remove $Label '$TargetPath': $($_.Exception.Message)"
        return $false
    }
}

function Remove-SafeManagedFile {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath
    )
    $safetyErr = Get-UninstallDeleteSafetyError -TargetPath $FilePath
    if ($safetyErr) {
        Write-Warning "Skipping removal of file '$FilePath': $safetyErr"
        return $false
    }
    if (-not (Test-Path -LiteralPath $FilePath)) {
        return $true
    }
    $attrs = [IO.File]::GetAttributes($FilePath)
    if (($attrs -band [IO.FileAttributes]::Directory) -ne 0) {
        Write-Warning "Skipping removal of '$FilePath': expected a regular file, found a directory"
        return $false
    }
    try {
        Remove-Item -LiteralPath $FilePath -Force -ErrorAction Stop
        return $true
    } catch {
        Write-Warning "Could not remove file '$FilePath': $($_.Exception.Message)"
        return $false
    }
}

# Trim trailing backslashes in path arguments before string quoting to prevent \" escaping issues under Windows CommandLineToArgvW
if ($InstallDir) { $InstallDir = $InstallDir.TrimEnd('\') }
if ($LogDir) { $LogDir = $LogDir.TrimEnd('\') }
if ($DataDir) { $DataDir = $DataDir.TrimEnd('\') }
if ($ConfigPath) { $ConfigPath = $ConfigPath.TrimEnd('\') }

if (-not (Test-ValidServiceName -Name $ServiceName)) {
    Write-Error "Invalid -ServiceName '$ServiceName': must match ^[A-Za-z0-9._-]+$ (1..256 chars, no '..' or path separators)."
    exit 1
}

# ==============================================================================
# 1. Administrator Elevation Check
# ==============================================================================
function Assert-Administrator {
    $currentIdentity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($currentIdentity)
    $isAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

    if (-not $isAdmin) {
        if (-not $NoElevate -and [Environment]::UserInteractive) {
            Write-Host "[INFO] Requesting Administrator privileges to uninstall Windows Service..." -ForegroundColor Yellow
            $scriptPath = $MyInvocation.PSCommandPath
            if (-not $scriptPath) {
                $scriptPath = $PSCommandPath
            }

            $boundCopy = @{}
            foreach ($key in $script:PSBoundParameters.Keys) {
                $boundCopy[$key] = $script:PSBoundParameters[$key]
            }
            try {
                $argList = Format-ElevatedArgumentList -ScriptPath $scriptPath -BoundParams $boundCopy
                Start-Process powershell.exe -Verb RunAs -ArgumentList $argList
                exit 0
            } catch {
                Write-Error "Failed to elevate privileges: $($_.Exception.Message)"
                exit 1
            }
        } else {
            Write-Error "Administrator privileges are required to deregister Windows Services. Please launch PowerShell as Administrator."
            exit 1
        }
    }
}

Assert-Administrator

Write-Host "`n========================================================" -ForegroundColor Cyan
Write-Host "  OxideSwarm Windows Background Service Uninstaller" -ForegroundColor Cyan
Write-Host "========================================================`n" -ForegroundColor Cyan

# ==============================================================================
# 2. Stop Service if Running
# ==============================================================================
$svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue

if ($svc) {
    Write-Host "[INFO] Found service '$ServiceName' in SCM (Status: $($svc.Status))."

    if ($svc.Status -ne 'Stopped') {
        Write-Host "[INFO] Stopping service '$ServiceName'..." -ForegroundColor Yellow
        try {
            Stop-Service -Name $ServiceName -Force -ErrorAction Stop
        } catch {
            Write-Warning "Stop-Service reported: $($_.Exception.Message)"
        }

        # Wait up to 10 seconds for process to exit cleanly
        $waitSec = 10
        $elapsed = 0
        while ($elapsed -lt $waitSec) {
            Start-Sleep -Seconds 1
            $elapsed++
            $svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
            if (-not $svc -or $svc.Status -eq 'Stopped') {
                break
            }
        }

        if ($svc -and $svc.Status -ne 'Stopped') {
            if ($Force) {
                Write-Host "[WARN] Service did not stop within $waitSec seconds. Forcing termination of worker processes under $InstallDir..." -ForegroundColor Red
                $procs = @()
                try { $procs = @(Get-CimInstance Win32_Process -ErrorAction Stop) } catch { $procs = @() }
                foreach ($p in $procs) {
                    if ($p.ExecutablePath -and (Test-ExecutableUnderInstallDir -ExecutablePath $p.ExecutablePath -InstallDir $InstallDir)) {
                        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
                    }
                }
                Start-Sleep -Seconds 1
            } else {
                Write-Warning "Service '$ServiceName' is still running. Pass -Force to terminate forcefully."
            }
        } else {
            Write-Host "[OK] Service '$ServiceName' stopped cleanly." -ForegroundColor Green
        }
    }
} else {
    Write-Host "[INFO] Service '$ServiceName' is not currently registered in SCM."
}

# ==============================================================================
# 3. Unregister / Delete Service from SCM
# ==============================================================================
if ($svc) {
    Write-Host "[INFO] Deregistering service '$ServiceName' from SCM..."

    # Check for WinSW wrapper uninstallation (refuse link/reparse-hijacked wrapper binary)
    $winswExe = Join-Path $InstallDir "$ServiceName.exe"
    $winswXml = Join-Path $InstallDir "$ServiceName.xml"
    $uninstalledViaWinSW = $false

    if ((Test-Path -LiteralPath $winswExe -PathType Leaf) -and (Test-Path -LiteralPath $winswXml -PathType Leaf)) {
        $winswSafetyErr = Get-UninstallDeleteSafetyError -TargetPath $winswExe
        if ($winswSafetyErr) {
            Write-Warning "Refusing to execute WinSW wrapper '$winswExe': $winswSafetyErr"
        } else {
            try {
                Write-Host "[INFO] Executing WinSW uninstall..."
                $global:LASTEXITCODE = 0
                $uOut = & $winswExe uninstall 2>&1 | Out-String
                Write-Host $uOut
                if ($LASTEXITCODE -eq 0) {
                    $uninstalledViaWinSW = $true
                } else {
                    Write-Warning "WinSW uninstall exited with code $LASTEXITCODE, falling back to sc.exe delete."
                }
            } catch {
                Write-Warning "WinSW uninstall failed, falling back to sc.exe delete: $($_.Exception.Message)"
            }
        }
    }

    if (-not $uninstalledViaWinSW) {
        $deleteOut = sc.exe delete $ServiceName 2>&1 | Out-String
        Write-Host $deleteOut
    }

    # Verify removal
    Start-Sleep -Seconds 1
    $verifySvc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if (-not $verifySvc) {
        Write-Host "[OK] Service '$ServiceName' removed from Service Control Manager." -ForegroundColor Green
    } else {
        Write-Warning "Service '$ServiceName' is marked for deletion and will be removed once all open handles close."
    }
}

# ==============================================================================
# 4. Clean System Environment Variables
# ==============================================================================
Write-Host "[INFO] Removing system environment variables..."
try {
    [Environment]::SetEnvironmentVariable("OXIDESWARM_BIN", $null, [EnvironmentVariableTarget]::Machine)
    [Environment]::SetEnvironmentVariable("OXIDESWARM_CONFIG", $null, [EnvironmentVariableTarget]::Machine)
    [Environment]::SetEnvironmentVariable("OXIDESWARM_LOG_DIR", $null, [EnvironmentVariableTarget]::Machine)
    # Set by older installers; a leftover value would override the configuration of any later install.
    [Environment]::SetEnvironmentVariable("OXIDESWARM_P2P_TICKET", $null, [EnvironmentVariableTarget]::Machine)
    Write-Host "[OK] Environment variables cleaned." -ForegroundColor Green
} catch {
    Write-Warning "Could not clear environment variables: $($_.Exception.Message)"
}

# ==============================================================================
# 5. Clean Installation & Data Files
# ==============================================================================
if (Test-Path -LiteralPath $InstallDir) {
    if ($PurgeData) {
        Write-Host "[WARN] -PurgeData specified. Removing complete installation directory: $InstallDir" -ForegroundColor Yellow
        if (Remove-SafeManagedTree -TargetPath $InstallDir -Label "installation directory") {
            Write-Host "[OK] Removed installation directory: $InstallDir" -ForegroundColor Green
        }
    } else {
        Write-Host "[INFO] Cleaning application binaries while preserving configuration and logs..."
        $binDir = Join-Path $InstallDir "bin"
        if (Test-Path -LiteralPath $binDir) {
            [void](Remove-SafeManagedTree -TargetPath $binDir -Label "bin directory")
        }

        # Remove wrapper executables (refusing symlinks/reparse points)
        foreach ($wrapperFile in @(
            (Join-Path $InstallDir "$ServiceName.exe"),
            (Join-Path $InstallDir "OxideSwarmService.exe"),
            (Join-Path $InstallDir "$ServiceName.xml"),
            (Join-Path $InstallDir "ServiceWrapper.cs")
        )) {
            if (Test-Path -LiteralPath $wrapperFile) {
                [void](Remove-SafeManagedFile -FilePath $wrapperFile)
            }
        }

        Write-Host "[OK] Binaries removed from $InstallDir." -ForegroundColor Green
        Write-Host "[INFO] Preserved config ($ConfigPath, which may hold a P2P ticket), the cluster secret next to it, and logs ($LogDir)." -ForegroundColor Cyan
        Write-Host "       Pass -PurgeData to permanently remove all log files, data sandboxes, the config and the secret copy." -ForegroundColor Cyan
    }
}

if ($PurgeData) {
    if (Test-Path -LiteralPath $LogDir) {
        Write-Host "[WARN] Purging log directory: $LogDir" -ForegroundColor Yellow
        if (Remove-SafeManagedTree -TargetPath $LogDir -Label "log directory") {
            Write-Host "[OK] Log directory purged." -ForegroundColor Green
        }
    }

    if (Test-Path -LiteralPath $DataDir) {
        Write-Host "[WARN] Purging data sandbox directory: $DataDir" -ForegroundColor Yellow
        if (Remove-SafeManagedTree -TargetPath $DataDir -Label "data sandbox directory") {
            Write-Host "[OK] Data sandbox directory purged." -ForegroundColor Green
        }
    }

    if (-not [string]::IsNullOrWhiteSpace($ConfigPath)) {
        if (Test-Path -LiteralPath $ConfigPath) {
            [void](Remove-SafeManagedFile -FilePath $ConfigPath)
        }
        $configParent = Split-Path -Parent $ConfigPath
        if (-not [string]::IsNullOrWhiteSpace($configParent)) {
            foreach ($secretFile in @('cluster.secret', 'p2p.ticket')) {
                $candSecret = Join-Path $configParent $secretFile
                if (Test-Path -LiteralPath $candSecret) {
                    [void](Remove-SafeManagedFile -FilePath $candSecret)
                }
            }
        }
    }

    $programDataOxide = "C:\ProgramData\OxideSwarm"
    $usesDefaultProgramData = (Test-PathUnderDirectory -CandidatePath $LogDir -ParentDir $programDataOxide) -or
        (Test-PathUnderDirectory -CandidatePath $DataDir -ParentDir $programDataOxide) -or
        (Test-PathUnderDirectory -CandidatePath $ConfigPath -ParentDir $programDataOxide)
    if ($usesDefaultProgramData -and (Test-Path -LiteralPath $programDataOxide)) {
        if (Remove-SafeManagedTree -TargetPath $programDataOxide -Label "ProgramData directory") {
            Write-Host "[OK] Purged $programDataOxide." -ForegroundColor Green
        }
    }
}

# ==============================================================================
# 6. Summary
# ==============================================================================
Write-Host "`n========================================================" -ForegroundColor Green
Write-Host "  OxideSwarm Windows Service Uninstallation Complete" -ForegroundColor Green
Write-Host "========================================================`n" -ForegroundColor Green
