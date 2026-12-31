# Install or upgrade SchoolOS Edge. Run from an Administrator PowerShell, in the
# folder that holds the downloaded program:
#
#   powershell -ExecutionPolicy Bypass -File install.ps1 -Code <PAIRING CODE>
#
# Leave -Code out when upgrading a PC that is already paired.
#Requires -RunAsAdministrator
param(
    [string]$Code,
    [string]$Cloud = "https://api.schoolos.pk",
    [string]$Source = (Join-Path $PSScriptRoot "schoolos-edge-windows-x86_64.exe")
)
$ErrorActionPreference = "Stop"

$dir = Join-Path $env:ProgramFiles "SchoolOS Edge"
$exe = Join-Path $dir "schoolos-edge.exe"

function Invoke-Edge {
    & $exe @args
    if ($LASTEXITCODE -ne 0) { throw "schoolos-edge $args failed" }
}

if (Get-Service SchoolOSEdge -ErrorAction SilentlyContinue) {
    Stop-Service SchoolOSEdge -Force
    Invoke-Edge service uninstall
}

New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item $Source $exe -Force
Unblock-File $exe

if ($Code) { Invoke-Edge pair $Code --cloud $Cloud }

# Terminals on the school's network push punches to Edge.
Remove-NetFirewallRule -DisplayName "SchoolOS Edge" -ErrorAction SilentlyContinue
New-NetFirewallRule -DisplayName "SchoolOS Edge" -Direction Inbound -Program $exe `
    -RemoteAddress LocalSubnet -Action Allow | Out-Null

Invoke-Edge service install
Invoke-Edge service start
Write-Host "SchoolOS Edge is installed and running."
