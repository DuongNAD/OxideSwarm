<#
.SYNOPSIS
    Convenience wrapper for Windows Agent Node Runner
#>
param(
    [string]$Hub = "ws://127.0.0.1:8088/ws",
    [string]$NodeId = "",
    [string]$BinaryPath = "",
    [switch]$NoShell
)
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($NodeId)) {
    $hostLabel = if (-not [string]::IsNullOrWhiteSpace($env:COMPUTERNAME)) { $env:COMPUTERNAME.ToLowerInvariant() } else { "unknown" }
    $NodeId = "node-windows-$hostLabel"
}
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$TargetScript = Join-Path $ScriptDir "windows\run_agent_node.ps1"
if (-not (Test-Path -LiteralPath $TargetScript -PathType Leaf)) {
    [Console]::Error.WriteLine("[ERROR] Missing Windows runner script: $TargetScript")
    exit 1
}
$targetItem = Get-Item -LiteralPath $TargetScript -Force
if (($targetItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
    [Console]::Error.WriteLine("[ERROR] Refusing reparse point runner script: $TargetScript")
    exit 1
}
$global:LASTEXITCODE = 0
if ($NoShell) {
    & $TargetScript -Hub $Hub -NodeId $NodeId -BinaryPath $BinaryPath -NoShell
} else {
    & $TargetScript -Hub $Hub -NodeId $NodeId -BinaryPath $BinaryPath
}
exit $LASTEXITCODE
