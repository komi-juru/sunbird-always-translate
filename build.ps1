param(
    [string[]]$Plugins = @("always-translate"),
    [switch]$Dev,
    [switch]$Install
)

$ErrorActionPreference = "Stop"
$env:PATH = "$env:USERPROFILE\.cargo\bin;$env:PATH"

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $root
# Avoid Windows \\?\ verbatim prefix from plugin-pack's fs::canonicalize(), which breaks MinGW ld.
$env:CARGO_TARGET_DIR = Join-Path $root "target"

if (-not (Get-Command plugin-pack -ErrorAction SilentlyContinue)) {
    throw "plugin-pack not found on PATH. Install it from outside this repo with: cargo install --locked --git https://github.com/sunbird-tools/sunbird --rev 8e0c24c295da665348d41b80b45263229f375b1c plugin-pack"
}
if (-not (Get-Command wasm-opt -ErrorAction SilentlyContinue)) {
    throw "wasm-opt not found on PATH. Install binaryen and add its bin directory to PATH."
}

$argsList = @()
if ($Dev) { $argsList += "--dev" }
$argsList += $Plugins
$argsList += @("--out", "dist")

& plugin-pack @argsList
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ($Install) {
    $sunbirdPlugins = Join-Path $env:LOCALAPPDATA "DiscordPhoenix\sunbird\plugins"
    New-Item -ItemType Directory -Force -Path $sunbirdPlugins | Out-Null
    foreach ($name in $Plugins) {
        $wasm = Join-Path $root "dist\$name.wasm"
        $dest = Join-Path $sunbirdPlugins "$name.wasm"
        Copy-Item $wasm $dest -Force
        $oldJs = Join-Path $sunbirdPlugins "$name.js"
        if (Test-Path $oldJs) { Remove-Item $oldJs -Force }
        Write-Host "Installed $dest"
    }
}
