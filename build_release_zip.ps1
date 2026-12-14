<#
.SYNOPSIS
    Builds a standalone Windows x64 release ZIP for Drive Vault with Supabase Cloud
    configuration embedded at compile time (no .env file required for end users).

.EXAMPLE
    .\build_release_zip.ps1
    .\build_release_zip.ps1 -Version "v1.1.0"
#>
param(
    [string]$Version = "v1.0.0"
)

$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$EnvFile = Join-Path $Root ".env"

if (-not (Test-Path $EnvFile)) {
    throw ".env file not found at $EnvFile. Please configure SUPABASE_URL and SUPABASE_ANON_KEY first."
}

# Read SUPABASE_* from .env without printing secret values
$envVars = @{}
Get-Content $EnvFile | ForEach-Object {
    $line = $_.Trim()
    if ($line -and -not $line.StartsWith("#") -and $line.Contains("=")) {
        $parts = $line.Split("=", 2)
        $k = $parts[0].Trim()
        $v = $parts[1].Trim().Trim('"').Trim("'")
        $envVars[$k] = $v
    }
}

$sbUrl = $envVars["SUPABASE_URL"]
$sbKey = $envVars["SUPABASE_ANON_KEY"]
$sbBucket = if ($envVars["SUPABASE_BUCKET"]) { $envVars["SUPABASE_BUCKET"] } else { "drive-vault" }
$sbProvider = if ($envVars["STORAGE_PROVIDER"]) { $envVars["STORAGE_PROVIDER"] } else { "supabase" }
$sbLimitGb = if ($envVars["STORAGE_LIMIT_GB"]) { $envVars["STORAGE_LIMIT_GB"] } else { "1" }

if (-not $sbUrl -or -not $sbKey) {
    throw "SUPABASE_URL and SUPABASE_ANON_KEY must be set in .env before packaging an end-user release."
}

# Add Cargo & WinLibs MinGW to PATH if present
if (Test-Path "$env:USERPROFILE\.cargo\bin") {
    $env:PATH = "$env:USERPROFILE\.cargo\bin;" + $env:PATH
}
$wl = Get-ChildItem "$env:LOCALAPPDATA\Microsoft\WinGet\Packages\BrechtSanders.WinLibs*" -Directory -ErrorAction SilentlyContinue | Select-Object -First 1
if ($wl -and (Test-Path "$($wl.FullName)\mingw64\bin")) {
    $env:PATH = "$($wl.FullName)\mingw64\bin;" + $env:PATH
}

# Embed Supabase config at compile time
$env:DRIVE_VAULT_SUPABASE_URL = $sbUrl
$env:DRIVE_VAULT_SUPABASE_ANON_KEY = $sbKey
$env:DRIVE_VAULT_SUPABASE_BUCKET = $sbBucket
$env:DRIVE_VAULT_STORAGE_PROVIDER = $sbProvider
$env:DRIVE_VAULT_STORAGE_LIMIT_GB = $sbLimitGb

Write-Host "=== Running Rust tests ===" -ForegroundColor Cyan
cargo test --manifest-path (Join-Path $Root "desktop\Cargo.toml")
if ($LASTEXITCODE -ne 0) { throw "Rust tests failed." }

Write-Host "=== Building release executable (Supabase Cloud embedded) ===" -ForegroundColor Cyan
cargo build --release --manifest-path (Join-Path $Root "desktop\Cargo.toml")
if ($LASTEXITCODE -ne 0) { throw "Cargo release build failed." }

$builtExe = Join-Path $Root "desktop\target\release\file_retriever_desktop.exe"
$dll = Get-ChildItem (Join-Path $Root "desktop\target\release\build") -Recurse -Filter "WebView2Loader.dll" -ErrorAction SilentlyContinue |
    Where-Object { $_.FullName -match "\\x64\\" } |
    Select-Object -First 1
if (-not $dll) {
    $fallbackDll = Join-Path $Root "WebView2Loader.dll"
    if (Test-Path $fallbackDll) { $dll = Get-Item $fallbackDll }
}
if (-not $dll) {
    throw "Could not locate x64 WebView2Loader.dll."
}

$distDir = Join-Path $Root "dist"
$stageDir = Join-Path $distDir "DriveVault"
$zipPath = Join-Path $distDir "DriveVault-$Version-Windows-x64.zip"

if (Test-Path $stageDir) { Remove-Item $stageDir -Recurse -Force }
if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
New-Item -ItemType Directory -Force -Path $stageDir | Out-Null

Copy-Item $builtExe (Join-Path $stageDir "DriveVault.exe") -Force
Copy-Item $dll.FullName (Join-Path $stageDir "WebView2Loader.dll") -Force

$howTo = @"
Drive Vault ($Version) - Windows 64-bit
=======================================

How to run:
1. Extract this entire folder anywhere on your PC (keep DriveVault.exe and WebView2Loader.dll together).
2. Double-click DriveVault.exe to launch.
   (If Windows SmartScreen appears on first launch, click "More info" -> "Run anyway".)
3. Sign Up for a new account or Sign In to access your shared Supabase Cloud vault.

Keyboard Shortcuts (press Ctrl+/ inside the app for the full list):
- Ctrl+R / F5   : Refresh without signing out
- Ctrl+V        : Paste copied folders/files directly from File Explorer
- Ctrl+Z / Y    : Undo / Redo (including restoring deleted files & folders)
- Ctrl+K or /   : Focus search bar
- Delete        : Delete selected folder or file
"@
[System.IO.File]::WriteAllText((Join-Path $stageDir "HOW_TO_RUN.txt"), ($howTo -replace "`r?`n", "`r`n"), [System.Text.Encoding]::UTF8)

Compress-Archive -Path $stageDir -DestinationPath $zipPath -Force

Write-Host ""
Write-Host "=== Release package ready! ===" -ForegroundColor Green
Get-Item $zipPath | Select-Object FullName, @{N="SizeMB";E={[math]::Round($_.Length / 1MB, 2)}} | Format-Table -AutoSize
