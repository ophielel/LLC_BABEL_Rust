[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
$workspace = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$manifest = Join-Path $workspace 'Cargo.toml'
$sourceCfst = Join-Path $workspace 'CFST\cfst.exe'
$expectedCfstHash = 'F8B38BBC265E8906D0F8549C84CC70653D8D798319DB63790FC57D018216702A'

cargo build --manifest-path $manifest --workspace --release --locked
if ($LASTEXITCODE -ne 0) {
    throw 'Rust release build failed.'
}

$actualCfstHash = (Get-FileHash -LiteralPath $sourceCfst -Algorithm SHA256).Hash
if ($actualCfstHash -ne $expectedCfstHash) {
    throw "CFST integrity check failed. Expected $expectedCfstHash, got $actualCfstHash."
}

$destination = Join-Path $workspace 'dist\LLC_BABEL'
$destinationCfst = Join-Path $destination 'CFST'
New-Item -ItemType Directory -Path $destinationCfst -Force | Out-Null

Copy-Item -LiteralPath (Join-Path $workspace 'target\release\llc-babel.exe') -Destination $destination -Force
Copy-Item -LiteralPath $sourceCfst -Destination $destinationCfst -Force
Copy-Item -LiteralPath (Join-Path $workspace 'CFST\ip.txt') -Destination $destinationCfst -Force
Copy-Item -LiteralPath (Join-Path $workspace 'LICENSE') -Destination $destination -Force
Copy-Item -LiteralPath (Join-Path $workspace 'THIRD_PARTY_NOTICES.md') -Destination $destination -Force

Write-Host "Local package created at: $destination"
