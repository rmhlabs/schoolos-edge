# Builds the Windows setup around a built schoolos-edge.exe. Needs NSIS.
param([Parameter(Mandatory)][string]$Exe, [Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = "Stop"

$makensis = "${env:ProgramFiles(x86)}\NSIS\makensis.exe"
if (-not (Test-Path $makensis)) {
    choco install nsis --yes --no-progress | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "couldn't install NSIS" }
}

$version = (& $Exe version).Split(" ")[1]
New-Item -ItemType Directory -Force (Split-Path $Out) | Out-Null
$Exe = (Resolve-Path $Exe).Path
$Out = Join-Path (Resolve-Path (Split-Path $Out)).Path (Split-Path $Out -Leaf)
& $makensis -V2 "-DVERSION=$version" "-DEXE=$Exe" "-DOUT=$Out" "$PSScriptRoot\setup.nsi"
if ($LASTEXITCODE -ne 0) { throw "couldn't build the setup" }
