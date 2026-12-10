# Builds one executable with the browser UI embedded, then runs its daemon and native UI.
# Enter API keys in the window's Settings. Run it with:
#   powershell -ExecutionPolicy Bypass -File start.ps1
param(
    [switch]$BuildOnly,
    [ValidateSet('daemon', 'ui', 'all')][string]$Restart
)

$ErrorActionPreference = "Stop"
Set-Location $PSScriptRoot

$trunkCommand = Get-Command trunk -ErrorAction SilentlyContinue
$trunkPath = if ($trunkCommand) { $trunkCommand.Source } else { Join-Path $PSScriptRoot 'target\web-tools\trunk.exe' }
if (!(Test-Path -LiteralPath $trunkPath)) {
    throw 'Install Trunk with cargo install --locked trunk, then rerun start.ps1.'
}
$bundledBindgen = Join-Path $PSScriptRoot 'target\web-tools\wasm-bindgen-0.2.130-x86_64-pc-windows-msvc'
$bundledWasmOpt = Join-Path $PSScriptRoot 'target\web-tools\binaryen-version_131\bin'
$previousPath = $env:PATH
try {
    if (Test-Path -LiteralPath $bundledBindgen) { $env:PATH = "$bundledBindgen;$env:PATH" }
    if (Test-Path -LiteralPath $bundledWasmOpt) { $env:PATH = "$bundledWasmOpt;$env:PATH" }
    rustup run nightly-2026-12-08 $trunkPath build --release
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
} finally {
    $env:PATH = $previousPath
}
cargo build --release --locked --bin agent
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
if ($BuildOnly) { exit 0 }
if ($Restart) {
    & "$PSScriptRoot\target\release\agent.exe" restart data $Restart
} else {
    & "$PSScriptRoot\target\release\agent.exe" ui data
}
exit $LASTEXITCODE
