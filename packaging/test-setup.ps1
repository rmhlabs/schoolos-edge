# Installs SchoolOS Edge with its setup on this PC, sends punches from a mock
# terminal to a mock SchoolOS, and removes it again. For CI: it leaves nothing.
#
#   ./packaging/test-setup.ps1 -Setup <schoolos-edge-setup.exe> -Examples <folder of the built examples>
#Requires -RunAsAdministrator
param([Parameter(Mandatory)][string]$Setup, [Parameter(Mandatory)][string]$Examples)
$ErrorActionPreference = "Stop"

$dir = "$env:ProgramFiles\SchoolOS Edge"
$state = "$env:ProgramData\SchoolOS Edge"
$cloud = "http://127.0.0.1:18090"
$log = New-TemporaryFile

function Install([string]$arguments) {
    (Start-Process $Setup -ArgumentList "/S $arguments /CLOUD=`"$cloud`"" -Wait -PassThru).ExitCode
}
function Wait-For([string]$what, [scriptblock]$done) {
    foreach ($try in 1..40) {
        if (& $done) { return }
        Start-Sleep 1
    }
    Get-Content $log, "$state\logs\*" -ErrorAction SilentlyContinue | Write-Host
    throw "waited in vain: $what"
}
function Events { [int]([regex]::Matches((Get-Content $log -Raw), "(\d+) events") | Select-Object -Last 1).Groups[1].Value }
function Edge-Process { Get-Process schoolos-edge -ErrorAction SilentlyContinue }

$mocks = @(
    Start-Process "$Examples\mock_terminal.exe" "127.0.0.1:18080" -PassThru
    Start-Process "$Examples\mock_cloud.exe" "127.0.0.1:18090 127.0.0.1:18080" -PassThru -RedirectStandardOutput $log
)
try {
    Start-Sleep 2

    if ((Install "/CODE=WRONG") -eq 0) { throw "a wrong code was accepted" }
    if (Test-Path "$dir\uninstall.exe") { throw "a wrong code left something installed" }

    if ((Install "/CODE=ABCD2345") -ne 0) { throw "the setup failed" }
    Wait-For "punches from the terminal" { (Events) -gt 0 }
    if ((icacls $state | Out-String) -match "Users") { throw "ordinary users can read the state" }
    if (-not (Get-NetFirewallRule -DisplayName "SchoolOS Edge")) { throw "no firewall rule" }

    # A crash: Windows starts it again.
    $before = (Edge-Process).Id
    Stop-Process $before -Force
    Wait-For "Windows restarting the service" { (Edge-Process) -and (Edge-Process).Id -ne $before }

    # An update keeps the connection, and needs no code.
    if ((Install "") -ne 0) { throw "the update failed" }
    $events = Events
    Wait-For "punches after the update" { (Events) -gt $events }

    Start-Process "$dir\uninstall.exe" "/S _?=$dir" -Wait
    if (Get-Service SchoolOSEdge -ErrorAction SilentlyContinue) { throw "the service is still there" }
    if (Edge-Process) { throw "the program still runs" }
    if (Test-Path $state) { throw "the connection is still there" }
    if (Test-Path "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\SchoolOSEdge") { throw "still listed in Windows" }
    # Run in place, the uninstaller can't remove itself.
    Remove-Item $dir -Recurse
}
finally { $mocks | Stop-Process -Force -ErrorAction SilentlyContinue }
Write-Host "The setup installs, reconnects, updates and removes SchoolOS Edge."
