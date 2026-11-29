# Build Emily on Windows: .\scripts\build-windows.ps1  (then: .\target\release\emily.exe install)
#
# sherpa-rs-sys (wake word, Emily's voice, voice check) copies its shared DLLs into
# target\<profile>\deps, a folder the current cargo layout no longer creates, and its build
# script fails without it. This script creates the folders first, then builds. The DLLs end up
# next to emily.exe, and `emily install` copies them with it.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
foreach ($profile in 'debug', 'release') {
    foreach ($sub in 'deps', 'examples') {
        New-Item -ItemType Directory -Force (Join-Path $target "$profile\$sub") | Out-Null
    }
}
Push-Location $root
try {
    cargo build --release -p emily
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    Pop-Location
}
Write-Host "Built $target\release\emily.exe. Install it with: $target\release\emily.exe install"
