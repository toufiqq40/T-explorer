# Builds the per-user MSI installer from target\release\T-explorer.exe with WiX Toolset v5:
#
#   dotnet tool install --global wix --version 5.0.2
#   cargo build --release
#   .\packaging\build-msi.ps1                                # dist\T-explorer-<version>-x64.msi
param(
    [string]$Exe = "target\release\T-explorer.exe",
    [string]$OutDir = "dist"
)
$ErrorActionPreference = "Stop"
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
try {
    $version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value

    New-Item -ItemType Directory -Force $OutDir | Out-Null
    $out = Join-Path $OutDir "T-explorer-$version-x64.msi"
    wix build packaging\wix\TExplorer.wxs -arch x64 -o $out `
        -d "Version=$version" `
        -d "Exe=$((Resolve-Path $Exe).Path)" `
        -d "Icon=$((Resolve-Path assets\t-explorer.ico).Path)"
    if ($LASTEXITCODE) { throw "wix build failed" }
    Remove-Item (Join-Path $OutDir "*.wixpdb") -ErrorAction SilentlyContinue
    Write-Host "Built $out"
}
finally {
    Pop-Location
}
