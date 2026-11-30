# Starts Qdrant (if needed), builds the Yew/WASM frontend when stale, then
# launches kb-server with the workbench listener. For local development only.
param(
    [ValidateRange(1, 65535)][int]$Port = 8090,
    [string]$Config
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

# Make a user-local Rust install visible to this process.
$cargoCommand = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargoCommand) {
    $cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
    if (Test-Path (Join-Path $cargoBin "cargo.exe")) {
        $env:PATH = "$cargoBin;$env:PATH"
    } else {
        throw "cargo not found. Install Rust stable first (https://rustup.rs)."
    }
}

# 1. Qdrant (idempotent).
powershell -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot "start-qdrant.ps1")

# 2. Refresh the local bundle after frontend or shared API type changes.
$uiDir = Join-Path $RepoRoot "crates\kb-dashboard-ui"
$sharedDir = Join-Path $RepoRoot "crates\kb-dashboard-types"
$dist = Get-Item -LiteralPath (Join-Path $uiDir "dist\index.html") -ErrorAction SilentlyContinue
$needsBuild = $null -eq $dist
if ($dist) {
    $sourceFiles = @(Get-ChildItem -LiteralPath $uiDir -File)
    $sourceFiles += Get-ChildItem -LiteralPath (Join-Path $uiDir "src"), $sharedDir -File -Recurse
    $newerFile = $sourceFiles | Where-Object LastWriteTimeUtc -gt $dist.LastWriteTimeUtc |
        Select-Object -First 1
    $needsBuild = $null -ne $newerFile
}
if ($needsBuild) {
    $rustupCommand = Get-Command rustup -ErrorAction SilentlyContinue
    if ($rustupCommand) {
        $targets = & rustup target list --installed
        if ($targets -notcontains "wasm32-unknown-unknown") {
            Write-Host "Adding wasm32-unknown-unknown target"
            & rustup target add wasm32-unknown-unknown
        }
    }

    $trunkPath = $null
    $trunkCommand = Get-Command trunk -ErrorAction SilentlyContinue
    if ($trunkCommand) {
        $trunkPath = $trunkCommand.Source
    } elseif (Test-Path (Join-Path $RepoRoot ".tools\trunk.exe")) {
        $trunkPath = Join-Path $RepoRoot ".tools\trunk.exe"
    }
    if (-not $trunkPath) {
        throw @"
trunk not found. Install it once, then rerun this script:
  cargo install trunk --locked
or download a release from https://github.com/trunk-rs/trunk/releases
"@
    }

    Write-Host "Building the dashboard frontend (trunk build --release)"
    Push-Location $uiDir
    try {
        & $trunkPath build --release
        if ($LASTEXITCODE -ne 0) { throw "trunk build failed ($LASTEXITCODE)." }
    } finally {
        Pop-Location
    }
}

# 3. Run both HTTP listeners in the same process.
$env:DASHBOARD_PORT = "$Port"
$env:DASHBOARD_HOST = "127.0.0.1"
$serverArgs = @()
if ($Config) { $serverArgs += @("--config", $Config) }
Write-Host "Starting kb-server with the workbench on http://127.0.0.1:$Port"
& cargo run -p kb-server -- @serverArgs
