<#
.SYNOPSIS
    Revokes all Windows NTFS DACL entries granted to the `oxideswarm.toolchain` capability SID
    by `rusty_grid_worker --isolation fs|fs+net`, restores the original DACL on `sandbox_base`,
    and deletes leftover `oxideswarm.task.*` AppContainer profiles when no worker is running.

.DESCRIPTION
    When `rusty_grid_worker` starts on Windows with `--isolation fs` or `--isolation fs+net`, it
    records every toolchain path and `sandbox_base` original SDDL in
    `<user_home>\.oxideswarm\windows_acl_grants.txt` (or `$env:RUSTY_GRID_ACL_GRANT_LOG`) before
    modifying any DACL for the custom capability SID `oxideswarm.toolchain` (derived via
    `DeriveCapabilitySidsFromName` in `kernelbase.dll`).

    Stop the worker before running this script. Running this script removes the
    `oxideswarm.toolchain` SID (both allow and deny ACEs, including explicit ACEs on
    non-reparse protected descendants) from every path listed in the manifest,
    restores the original DACL SDDL on `sandbox_base`, deletes leftover `oxideswarm.task.*`
    AppContainer profiles (with retry backoff) and stale worker lock files, and clears
    the manifest when every entry was applied (or deletes it with `-RemoveManifest`) so that turning off isolation or
    uninstalling OxideSwarm leaves zero permanent ACL changes behind.

    Supports both Windows PowerShell 5.1 (`powershell.exe`, invoked by the `.cmd` launchers) and
    PowerShell 7+ (`pwsh`).

.PARAMETER ManifestPath
    Path to the ACL grant manifest written by the worker. Defaults to
    `$env:RUSTY_GRID_ACL_GRANT_LOG` if set, otherwise
    `$env:OXIDESWARM_HOME\windows_acl_grants.txt` if `$env:OXIDESWARM_HOME` is set, otherwise
    `$env:USERPROFILE\.oxideswarm\windows_acl_grants.txt`.

.PARAMETER Paths
    Optional explicit paths from which to remove the `oxideswarm.toolchain` capability SID.

.PARAMETER RemoveManifest
    Delete the manifest file after successfully revoking all recorded ACEs.

.PARAMETER DryRun
    Print the actions that would be executed without modifying any ACLs or profiles.
#>
[CmdletBinding()]
param(
    [string]$ManifestPath = "",
    [string[]]$Paths = @(),
    [switch]$RemoveManifest,
    [switch]$DryRun,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

if ($PSVersionTable.PSVersion.Major -lt 6 -and $env:SystemRoot) {
    $winPsModules = Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\Modules'
    if (Test-Path -LiteralPath $winPsModules) {
        $env:PSModulePath = $winPsModules
    }
}

if (-not ('OxideSwarmIsolationNative' -as [type])) {
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;

public static class OxideSwarmIsolationNative {
    [DllImport("kernelbase.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool DeriveCapabilitySidsFromName(
        string CapName,
        out IntPtr CapabilityGroupSids,
        out uint CapabilityGroupSidCount,
        out IntPtr CapabilitySids,
        out uint CapabilitySidCount);

    [DllImport("userenv.dll", CharSet = CharSet.Unicode)]
    public static extern int DeleteAppContainerProfile(string pszAppContainerName);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool ConvertSidToStringSidW(IntPtr Sid, out IntPtr StringSid);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool ConvertStringSidToSidW(string StringSid, out IntPtr Sid);

    [DllImport("advapi32.dll", CharSet = CharSet.Unicode)]
    private static extern uint GetNamedSecurityInfoW(
        string pObjectName,
        int ObjectType,
        uint SecurityInfo,
        out IntPtr ppsidOwner,
        out IntPtr ppsidGroup,
        out IntPtr ppDacl,
        out IntPtr ppSacl,
        out IntPtr ppSecurityDescriptor);

    [StructLayout(LayoutKind.Sequential)]
    private struct ACL_SIZE_INFORMATION {
        public uint AceCount;
        public uint AclBytesInUse;
        public uint AclBytesFree;
    }

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetAclInformation(
        IntPtr pAcl,
        ref ACL_SIZE_INFORMATION pAclInformation,
        uint nAclInformationLength,
        int dwAclInformationClass);

    [DllImport("advapi32.dll", SetLastError = true)]
    private static extern bool GetAce(IntPtr pAcl, uint dwAceIndex, out IntPtr pAce);

    [DllImport("advapi32.dll")]
    private static extern bool EqualSid(IntPtr pSid1, IntPtr pSid2);

    [DllImport("kernel32.dll")]
    private static extern IntPtr LocalFree(IntPtr hMem);

    [StructLayout(LayoutKind.Sequential)]
    private struct OVERLAPPED {
        public IntPtr Internal;
        public IntPtr InternalHigh;
        public uint Offset;
        public uint OffsetHigh;
        public IntPtr hEvent;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool LockFileEx(
        Microsoft.Win32.SafeHandles.SafeFileHandle hFile,
        uint dwFlags,
        uint dwReserved,
        uint nNumberOfBytesToLockLow,
        uint nNumberOfBytesToLockHigh,
        ref OVERLAPPED lpOverlapped);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool UnlockFileEx(
        Microsoft.Win32.SafeHandles.SafeFileHandle hFile,
        uint dwReserved,
        uint nNumberOfBytesToUnlockLow,
        uint nNumberOfBytesToUnlockHigh,
        ref OVERLAPPED lpOverlapped);

    // Opens the ACL grant manifest with share flags compatible with Rust's OpenOptions and
    // acquires a blocking shared LockFileEx lock over the full 64-bit byte range, matching
    // `append_manifest_line_if_absent`'s `File::lock()` (BUG-47 / BUG-57). Returns null if
    // the file does not exist.
    public static string[] ReadManifestLinesSharedLocked(string path) {
        System.IO.FileStream fs;
        try {
            fs = new System.IO.FileStream(
                path,
                System.IO.FileMode.Open,
                System.IO.FileAccess.Read,
                System.IO.FileShare.ReadWrite | System.IO.FileShare.Delete);
        } catch (System.IO.FileNotFoundException) {
            return null;
        } catch (System.IO.DirectoryNotFoundException) {
            return null;
        }
        using (fs) {
            OVERLAPPED ov = new OVERLAPPED();
            if (!LockFileEx(fs.SafeFileHandle, 0, 0, 0xFFFFFFFFu, 0xFFFFFFFFu, ref ov)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            }
            try {
                var lines = new System.Collections.Generic.List<string>();
                using (var reader = new System.IO.StreamReader(fs, new System.Text.UTF8Encoding(false), true, 4096, true)) {
                    string line;
                    while ((line = reader.ReadLine()) != null) {
                        lines.Add(line);
                    }
                }
                return lines.ToArray();
            } finally {
                UnlockFileEx(fs.SafeFileHandle, 0, 0xFFFFFFFFu, 0xFFFFFFFFu, ref ov);
            }
        }
    }

    // Truncates the ACL grant manifest to 0 bytes under a blocking exclusive LockFileEx lock
    // (LOCKFILE_EXCLUSIVE_LOCK = 2), matching append_manifest_line_if_absent's File::lock().
    // Returns false if the file does not exist.
    public static bool TruncateManifestExclusiveLocked(string path) {
        System.IO.FileStream fs;
        try {
            fs = new System.IO.FileStream(
                path,
                System.IO.FileMode.Open,
                System.IO.FileAccess.ReadWrite,
                System.IO.FileShare.ReadWrite | System.IO.FileShare.Delete);
        } catch (System.IO.FileNotFoundException) {
            return false;
        } catch (System.IO.DirectoryNotFoundException) {
            return false;
        }
        using (fs) {
            OVERLAPPED ov = new OVERLAPPED();
            if (!LockFileEx(fs.SafeFileHandle, 2u, 0, 0xFFFFFFFFu, 0xFFFFFFFFu, ref ov)) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            }
            try {
                fs.SetLength(0);
                fs.Flush(true);
                return true;
            } finally {
                UnlockFileEx(fs.SafeFileHandle, 0, 0xFFFFFFFFu, 0xFFFFFFFFu, ref ov);
            }
        }
    }

    // Sets `unchecked` when the DACL of `path` could not be read in full.
    private static bool HasExplicitSidAce(string path, IntPtr targetSid, out bool isUnchecked) {
        isUnchecked = false;
        IntPtr owner, group, dacl, sacl, sd;
        uint rc = GetNamedSecurityInfoW(path, 1, 4u, out owner, out group, out dacl, out sacl, out sd);
        if (rc != 0) {
            if (sd != IntPtr.Zero) LocalFree(sd);
            isUnchecked = true;
            return false;
        }
        try {
            if (dacl == IntPtr.Zero) return false;
            ACL_SIZE_INFORMATION aclInfo = new ACL_SIZE_INFORMATION();
            if (!GetAclInformation(dacl, ref aclInfo, (uint)Marshal.SizeOf(typeof(ACL_SIZE_INFORMATION)), 2)) {
                isUnchecked = true;
                return false;
            }
            for (uint i = 0; i < aclInfo.AceCount; i++) {
                IntPtr acePtr;
                if (!GetAce(dacl, i, out acePtr) || acePtr == IntPtr.Zero) {
                    isUnchecked = true;
                    continue;
                }
                byte aceType = Marshal.ReadByte(acePtr, 0);
                byte aceFlags = Marshal.ReadByte(acePtr, 1);
                if ((aceType == 0 || aceType == 1) && (aceFlags & 0x10) == 0) {
                    IntPtr aceSid = IntPtr.Add(acePtr, 8);
                    if (EqualSid(aceSid, targetSid)) {
                        return true;
                    }
                }
            }
            return false;
        } finally {
            if (sd != IntPtr.Zero) LocalFree(sd);
        }
    }

    // Walks non-reparse descendants of rootDir (never traversing junctions or symlinks) and
    // returns every descendant that carries an explicit (non-inherited) allow or deny ACE for
    // sidString. `uncheckedCount` is the number of folders and entries that could not be
    // examined (access denied, path too long, ...): an ACE may remain on or below them.
    public static string[] FindNonReparseDescendantsWithExplicitSid(string rootDir, string sidString, out int uncheckedCount) {
        uncheckedCount = 0;
        IntPtr targetSid;
        if (!ConvertStringSidToSidW(sidString, out targetSid) || targetSid == IntPtr.Zero) {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
        try {
            var matches = new System.Collections.Generic.List<string>();
            var stack = new System.Collections.Generic.Stack<string>();
            stack.Push(rootDir);
            while (stack.Count > 0) {
                string dir = stack.Pop();
                string[] entries;
                try {
                    entries = System.IO.Directory.GetFileSystemEntries(dir);
                } catch {
                    uncheckedCount++;
                    continue;
                }
                foreach (string entry in entries) {
                    System.IO.FileAttributes attrs;
                    try {
                        attrs = System.IO.File.GetAttributes(entry);
                    } catch {
                        uncheckedCount++;
                        continue;
                    }
                    if ((attrs & System.IO.FileAttributes.ReparsePoint) != 0) {
                        continue;
                    }
                    bool isUnchecked;
                    if (HasExplicitSidAce(entry, targetSid, out isUnchecked)) {
                        matches.Add(entry);
                    }
                    if (isUnchecked) {
                        uncheckedCount++;
                    }
                    if ((attrs & System.IO.FileAttributes.Directory) != 0) {
                        stack.Push(entry);
                    }
                }
            }
            return matches.ToArray();
        } finally {
            LocalFree(targetSid);
        }
    }

    public static string GetToolchainCapabilitySid() {
        IntPtr groupSids = IntPtr.Zero;
        uint groupCount = 0;
        IntPtr capSids = IntPtr.Zero;
        uint capCount = 0;
        if (!DeriveCapabilitySidsFromName(
            "oxideswarm.toolchain",
            out groupSids,
            out groupCount,
            out capSids,
            out capCount))
        {
            throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
        }
        try {
            if (capCount == 0 || capSids == IntPtr.Zero) {
                throw new InvalidOperationException("DeriveCapabilitySidsFromName returned 0 capability SIDs.");
            }
            IntPtr firstSid = Marshal.ReadIntPtr(capSids);
            IntPtr strPtr = IntPtr.Zero;
            if (!ConvertSidToStringSidW(firstSid, out strPtr) || strPtr == IntPtr.Zero) {
                throw new System.ComponentModel.Win32Exception(Marshal.GetLastWin32Error());
            }
            try {
                return Marshal.PtrToStringUni(strPtr);
            } finally {
                LocalFree(strPtr);
            }
        } finally {
            if (groupSids != IntPtr.Zero) {
                for (int i = 0; i < (int)groupCount; i++) {
                    IntPtr s = Marshal.ReadIntPtr(groupSids, i * IntPtr.Size);
                    if (s != IntPtr.Zero) LocalFree(s);
                }
                LocalFree(groupSids);
            }
            if (capSids != IntPtr.Zero) {
                for (int i = 0; i < (int)capCount; i++) {
                    IntPtr s = Marshal.ReadIntPtr(capSids, i * IntPtr.Size);
                    if (s != IntPtr.Zero) LocalFree(s);
                }
                LocalFree(capSids);
            }
        }
    }
}
"@
}

$toolchainSid = [OxideSwarmIsolationNative]::GetToolchainCapabilitySid()
Write-Host "oxideswarm.toolchain capability SID: $toolchainSid"

if ([string]::IsNullOrWhiteSpace($ManifestPath)) {
    if (-not [string]::IsNullOrWhiteSpace($env:RUSTY_GRID_ACL_GRANT_LOG)) {
        $ManifestPath = $env:RUSTY_GRID_ACL_GRANT_LOG
    } elseif (-not [string]::IsNullOrWhiteSpace($env:OXIDESWARM_HOME)) {
        $ManifestPath = Join-Path $env:OXIDESWARM_HOME "windows_acl_grants.txt"
    } else {
        $ManifestPath = Join-Path $env:USERPROFILE ".oxideswarm\windows_acl_grants.txt"
    }
}

Write-Host "ManifestPath: $ManifestPath"

$targetPaths = New-Object System.Collections.Generic.List[string]
$sddlRestores = New-Object System.Collections.Generic.List[pscustomobject]

foreach ($p in $Paths) {
    if (-not [string]::IsNullOrWhiteSpace($p) -and -not $targetPaths.Contains($p)) {
        $targetPaths.Add($p)
    }
}

$manifestLines = [OxideSwarmIsolationNative]::ReadManifestLinesSharedLocked($ManifestPath)
if ($null -ne $manifestLines) {
    foreach ($rawLine in $manifestLines) {
        $trimmed = $rawLine.TrimStart([char]0xFEFF).Trim()
        if ([string]::IsNullOrWhiteSpace($trimmed)) {
            continue
        }
        if ($trimmed.StartsWith("SDDL|")) {
            $parts = $trimmed.Split('|', 3)
            if ($parts.Length -eq 3 -and -not [string]::IsNullOrWhiteSpace($parts[1]) -and -not [string]::IsNullOrWhiteSpace($parts[2])) {
                $sddlRestores.Add([pscustomobject]@{
                    Path = $parts[1]
                    Sddl = $parts[2]
                })
            }
        } elseif (-not $targetPaths.Contains($trimmed)) {
            $targetPaths.Add($trimmed)
        }
    }
} else {
    Write-Host "No manifest file found at $ManifestPath"
}

$cimQueryFailed = $false
$runningWorkers = @()
try {
    $runningWorkers = @(Get-CimInstance Win32_Process -ErrorAction Stop |
        Where-Object {
            $_.Name -in @('oxideswarm.exe', 'rusty-grid.exe') -and
            $_.CommandLine -match '(?:oxideswarm|rusty-grid)(?:\.exe)?["'']?\s+(worker)(\s|$)'
        })
} catch {
    $cimQueryFailed = $true
}
if (-not $cimQueryFailed -and -not [string]::IsNullOrWhiteSpace($env:OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT)) {
    $scopePrefix = [IO.Path]::GetFullPath($env:OXIDESWARM_REVOKE_WORKER_SCOPE_ROOT).TrimEnd('\', '/') + '\'
    $runningWorkers = @($runningWorkers | Where-Object {
        (-not [string]::IsNullOrWhiteSpace($_.ExecutablePath) -and [IO.Path]::GetFullPath($_.ExecutablePath).StartsWith($scopePrefix, [StringComparison]::OrdinalIgnoreCase)) -or
        (-not [string]::IsNullOrWhiteSpace($_.CommandLine) -and $_.CommandLine.IndexOf($scopePrefix, [StringComparison]::OrdinalIgnoreCase) -ge 0)
    })
}
$lockHeld = $false
$staleLockFiles = New-Object System.Collections.Generic.List[string]
$seenTempDirs = New-Object System.Collections.Generic.HashSet[string]([StringComparer]::OrdinalIgnoreCase)
foreach ($rawTempDir in @($env:TMP, $env:TEMP)) {
    if ([string]::IsNullOrWhiteSpace($rawTempDir) -or -not (Test-Path -LiteralPath $rawTempDir)) {
        continue
    }
    # A redirected %TMP% (junction) is normal and the worker writes its lock through it, so the
    # directory itself is not filtered; reparse-point lock files are skipped below.
    $normTempDir = [IO.Path]::GetFullPath($rawTempDir).TrimEnd('\', '/')
    if (-not $seenTempDirs.Add($normTempDir)) {
        continue
    }
    foreach ($lf in Get-ChildItem -LiteralPath $rawTempDir -Filter "oxideswarm.task.*.lock" -File -Force -ErrorAction SilentlyContinue) {
        if (($lf.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            continue
        }
        try {
            $fs = [System.IO.File]::Open($lf.FullName, [System.IO.FileMode]::Open, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None)
            $fs.Close()
            if (-not $staleLockFiles.Contains($lf.FullName)) {
                $staleLockFiles.Add($lf.FullName)
            }
        } catch {
            $lockHeld = $true
            break
        }
    }
    if ($lockHeld) {
        break
    }
}

if (($cimQueryFailed -or $runningWorkers.Count -gt 0 -or $lockHeld) -and -not $Force -and -not $DryRun) {
    if ($cimQueryFailed) {
        Write-Warning "Refusing to revoke isolation ACL grants while Win32_Process query failed (worker status unknown); pass -Force to override."
    } else {
        Write-Warning "Refusing to revoke isolation ACL grants, restore sandbox_base SDDL, or sweep oxideswarm.task.* AppContainer profiles while another worker is running; stop all workers first (or pass -Force)."
    }
    exit 2
}

$failures = 0
$uncheckedTotal = 0
# Set when a recorded grant or restore was not applied: the manifest is then the only record of it
# and must not be cleared. A forced run beside a live worker may also append to it.
$keepManifest = $cimQueryFailed -or $runningWorkers.Count -gt 0 -or $lockHeld

# The worker's `<manifest>.verified` cache says which protected descendants already carry the ACE.
# Drop it before the first revoke, so a run that fails half-way cannot leave it claiming they do.
if (-not $DryRun) {
    $verifiedItem = Get-Item -LiteralPath "$ManifestPath.verified" -Force -ErrorAction SilentlyContinue
    if ($null -ne $verifiedItem -and -not $verifiedItem.PSIsContainer -and (($verifiedItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0)) {
        Remove-Item -LiteralPath $verifiedItem.FullName -Force
    }
}

foreach ($restore in $sddlRestores) {
    $rPath = $restore.Path
    $rSddl = $restore.Sddl
    if (-not (Test-Path -LiteralPath $rPath)) {
        Write-Host "Skipping missing SDDL restore path: $rPath"
        $keepManifest = $true
        continue
    }
    $item = Get-Item -LiteralPath $rPath -Force
    if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        Write-Host "Skipping reparse point SDDL restore: $rPath"
        $keepManifest = $true
        continue
    }
    $leaf = Split-Path -Leaf $rPath
    if ($leaf -notin @('sandboxes', 'workspaces') -or -not $item.PSIsContainer) {
        Write-Warning "Refusing SDDL restore on non-sandbox/workspace base path: $rPath"
        $keepManifest = $true
        continue
    }
    try {
        $dirInfo = New-Object System.IO.DirectoryInfo($rPath)
        if ('System.IO.FileSystemAclExtensions' -as [type]) {
            $curAcl = [System.IO.FileSystemAclExtensions]::GetAccessControl($dirInfo, [System.Security.AccessControl.AccessControlSections]::Access)
        } else {
            $curAcl = $dirInfo.GetAccessControl([System.Security.AccessControl.AccessControlSections]::Access)
        }
        $curSddl = $curAcl.GetSecurityDescriptorSddlForm([System.Security.AccessControl.AccessControlSections]::Access)
        if ($curSddl -notlike "*$toolchainSid*") {
            Write-Host "Skipping SDDL restore on $rPath (current DACL does not contain *$toolchainSid)"
            continue
        }
        if ($DryRun) {
            Write-Host "[DryRun] Restore-AclSddl `"$rPath`" `"$rSddl`""
        } else {
            Write-Host "Restoring original DACL SDDL on: $rPath"
            $acl = New-Object System.Security.AccessControl.DirectorySecurity
            $acl.SetSecurityDescriptorSddlForm($rSddl, [System.Security.AccessControl.AccessControlSections]::Access)
            if ('System.IO.FileSystemAclExtensions' -as [type]) {
                [System.IO.FileSystemAclExtensions]::SetAccessControl($dirInfo, $acl)
            } else {
                $dirInfo.SetAccessControl($acl)
            }
        }
    } catch {
        Write-Warning "Failed to restore original DACL SDDL on $($rPath): $($_.Exception.Message)"
        $failures++
    }
}

foreach ($target in $targetPaths) {
    if (-not (Test-Path -LiteralPath $target)) {
        Write-Host "Skipping missing path: $target"
        $keepManifest = $true
        continue
    }
    $item = Get-Item -LiteralPath $target -Force
    if (($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
        Write-Host "Skipping reparse point: $target"
        $keepManifest = $true
        continue
    }
    if ($DryRun) {
        Write-Host "[DryRun] icacls `"$target`" /remove `"*$toolchainSid`" /c /q"
    } else {
        Write-Host "Revoking *$toolchainSid on: $target"
        $global:LASTEXITCODE = 0
        & icacls.exe $target /remove "*$toolchainSid" /c /q | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "icacls /remove exited with code $LASTEXITCODE on: $target"
            $failures++
        }
    }
    if ($item.PSIsContainer) {
        $uncheckedHere = 0
        $explicitDescendants = [OxideSwarmIsolationNative]::FindNonReparseDescendantsWithExplicitSid($target, $toolchainSid, [ref]$uncheckedHere)
        $uncheckedTotal += $uncheckedHere
        foreach ($child in $explicitDescendants) {
            $childItem = Get-Item -LiteralPath $child -Force -ErrorAction SilentlyContinue
            if ($null -eq $childItem) {
                $uncheckedTotal++
                continue
            }
            if (($childItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
                continue
            }
            if ($DryRun) {
                Write-Host "[DryRun] icacls `"$child`" /remove `"*$toolchainSid`" /c /q"
            } else {
                Write-Host "Revoking explicit descendant *$toolchainSid on: $child"
                $global:LASTEXITCODE = 0
                & icacls.exe $child /remove "*$toolchainSid" /c /q | Out-Null
                if ($LASTEXITCODE -ne 0) {
                    Write-Warning "icacls /remove exited with code $LASTEXITCODE on: $child"
                    $failures++
                }
            }
        }
    }
}

if ($uncheckedTotal -gt 0) {
    Write-Warning "$uncheckedTotal folder(s) or file(s) could not be examined; *$toolchainSid ACEs may remain on them."
    $keepManifest = $true
}

$packagesDir = Join-Path $env:LOCALAPPDATA "Packages"
if (Test-Path -LiteralPath $packagesDir) {
    Get-ChildItem -LiteralPath $packagesDir -Directory -Force -ErrorAction SilentlyContinue | ForEach-Object {
        if (($_.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            return
        }
        $prefix = ($_.Name -split '_')[0]
        if ($prefix.StartsWith("oxideswarm.task.")) {
            if ($DryRun) {
                Write-Host "[DryRun] DeleteAppContainerProfile($prefix)"
            } else {
                $hr = [OxideSwarmIsolationNative]::DeleteAppContainerProfile($prefix)
                for ($attempt = 0; $attempt -lt 50 -and $hr -lt 0 -and (Test-Path -LiteralPath $_.FullName); $attempt++) {
                    Start-Sleep -Milliseconds 50
                    $hr = [OxideSwarmIsolationNative]::DeleteAppContainerProfile($prefix)
                }
                if ($hr -ge 0 -or -not (Test-Path -LiteralPath $_.FullName)) {
                    Write-Host "Deleted leftover AppContainer profile $prefix (HRESULT 0x$($hr.ToString('x8')))"
                } else {
                    Write-Warning "Failed to delete leftover AppContainer profile $prefix (HRESULT 0x$($hr.ToString('x8')))"
                    $failures++
                }
            }
        }
    }
}

if ($failures -gt 0) {
    Write-Warning "Completed with $failures failure(s); keeping manifest: $ManifestPath"
    exit 1
}

if (-not $DryRun) {
    foreach ($lockPath in $staleLockFiles) {
        $lockItem = Get-Item -LiteralPath $lockPath -Force -ErrorAction SilentlyContinue
        if ($null -ne $lockItem -and -not $lockItem.PSIsContainer -and (($lockItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0)) {
            Remove-Item -LiteralPath $lockPath -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($RemoveManifest -and -not $DryRun -and (Test-Path -LiteralPath $ManifestPath)) {
    Remove-Item -LiteralPath $ManifestPath -Force
    Write-Host "Removed manifest: $ManifestPath"
} elseif (-not $DryRun -and $null -ne $manifestLines -and $keepManifest) {
    Write-Host "Keeping manifest (some entries were skipped or a worker may be running): $ManifestPath"
} elseif (-not $DryRun -and $null -ne $manifestLines) {
    try {
        if ([OxideSwarmIsolationNative]::TruncateManifestExclusiveLocked($ManifestPath)) {
            Write-Host "Cleared manifest: $ManifestPath"
        }
    } catch {
        Write-Warning "Failed to clear manifest $($ManifestPath): $($_.Exception.Message)"
        exit 1
    }
}
exit 0
