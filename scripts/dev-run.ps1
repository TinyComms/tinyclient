<#
.SYNOPSIS
    Build and launch this checkout of tinyclient in an isolated named profile (default: dev)
    side-by-side with your installed tinyclient, or pack a portable zip for friends to test.

.DESCRIPTION
    Stages chatd.exe, mediad.exe, tinyclient-login.exe, and tinyclient.exe into a per-profile bin
    folder under %LOCALAPPDATA%\tinyclient-dev-bin\<Profile> so running the app never locks
    Cargo's target/ directory during rebuilds and never collides with your installed tinyclient.

    Unlike demo-shell.ps1 (which uses TINYCLIENT_DIR and fake data), dev-run.ps1 uses
    TINYCLIENT_PROFILE=<Profile> so real sign-in to Slack, Discord, Teams, Telegram, Signal,
    and TinyServer works and persists across rebuilds in an isolated data dir and Credential
    Manager namespace (tinyclient-<Profile>).

.EXAMPLE
    .\scripts\dev-run.ps1
    .\scripts\dev-run.ps1 -Profile staging
    .\scripts\dev-run.ps1 -NoBuild
    .\scripts\dev-run.ps1 -Release -Pack
    .\scripts\dev-run.ps1 -Stop
#>
param(
    [string]$Profile = "dev",
    [switch]$Release,
    [switch]$NoBuild,
    [switch]$Pack,
    [string]$OutDir = "",
    [switch]$Stop
)

$ErrorActionPreference = "Stop"

$Profile = $Profile.Trim().ToLowerInvariant()
if ($Profile -eq "" -or $Profile -eq "default" -or $Profile -notmatch '^[a-z0-9][a-z0-9_-]{0,31}$') {
    throw "Invalid -Profile '$Profile'. Use 1..32 lowercase letters, digits, '-' or '_', not 'default'."
}

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$CargoTargetRoot = $null
try {
    Push-Location $RepoRoot
    $metaJson = & cargo metadata --no-deps --format-version 1 2>$null
    if ($LASTEXITCODE -eq 0 -and $metaJson) {
        $CargoTargetRoot = ($metaJson | ConvertFrom-Json).target_directory
    }
} catch {} finally {
    Pop-Location
}
if (-not $CargoTargetRoot) {
    $CargoTargetRoot = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $RepoRoot "target" }
}

$Flavor = if ($Release) { "release" } else { "debug" }
$TargetDir = Join-Path $CargoTargetRoot $Flavor
$StageRoot = Join-Path $env:LOCALAPPDATA "tinyclient-dev-bin\$Profile"
$PidFile = Join-Path $StageRoot "dev-pids.json"
$Binaries = @("chatd.exe", "mediad.exe", "tinyclient-login.exe", "tinyclient.exe")

function Stop-ProfileProcesses {
    if (Test-Path $PidFile) {
        try {
            $saved = Get-Content $PidFile -Raw | ConvertFrom-Json
            foreach ($procId in @($saved.client, $saved.chatd)) {
                if ($procId) {
                    Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue
                }
            }
        } catch {}
        Remove-Item $PidFile -Force -ErrorAction SilentlyContinue
    }
    try {
        Get-CimInstance Win32_Process -Filter "Name = 'chatd.exe' OR Name = 'mediad.exe' OR Name = 'tinyclient.exe' OR Name = 'tinyclient-login.exe'" | ForEach-Object {
            if ($_.ExecutablePath -and $_.ExecutablePath.StartsWith($StageRoot, [System.StringComparison]::OrdinalIgnoreCase)) {
                Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            }
        }
    } catch {}
    Start-Sleep -Milliseconds 200
}

if ($Stop) {
    Stop-ProfileProcesses
    Write-Host "Stopped profile '$Profile' processes." -ForegroundColor Yellow
    exit 0
}

if (-not $NoBuild) {
    $toolchainArgs = @()
    $hasMsvc = (Test-Path "C:\Program Files\Microsoft Visual Studio") -or (Test-Path "C:\Program Files (x86)\Microsoft Visual Studio") -or $env:LIB
    if (-not $hasMsvc) {
        # The windows-gnu host, at the version rust-toolchain.toml names, so that this builds with
        # the same compiler as everything else.
        $channel = (Select-String -Path (Join-Path $RepoRoot "rust-toolchain.toml") -Pattern '^channel = "(.*)"').Matches[0].Groups[1].Value
        $gnu = "$channel-x86_64-pc-windows-gnu"
        $toolchains = (& rustup toolchain list 2>$null) -join "`n"
        if ($toolchains -match [regex]::Escape($gnu)) {
            $toolchainArgs = @("+$gnu")
        } else {
            Write-Warning "Rust $gnu is not installed, so cargo builds with the compiler rust-toolchain.toml names, for the MSVC host, and linking may fail. Install it once: rustup toolchain install $gnu --force-non-host"
        }
    }
    $buildArgs = @("build")
    if ($Release) { $buildArgs += "--release" }
    $buildArgs += @("-p", "chatd", "-p", "mediad", "-p", "login", "-p", "tinyclient", "--features", "tinyclient/gui")
    Write-Host "Building $Flavor binaries for profile '$Profile'..." -ForegroundColor Cyan
    Push-Location $RepoRoot
    try {
        & cargo @toolchainArgs @buildArgs
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

foreach ($bin in $Binaries) {
    $src = Join-Path $TargetDir $bin
    if (-not (Test-Path $src)) {
        throw "Missing $src. Re-run without -NoBuild."
    }
}

if ($Pack) {
    $destRoot = if ($OutDir) { $OutDir } else { Join-Path $RepoRoot "dist" }
    New-Item -ItemType Directory -Path $destRoot -Force | Out-Null
    $sha = (& git -C $RepoRoot rev-parse --short=7 HEAD 2>$null)
    if (-not $sha) { $sha = "local" }
    $packDir = Join-Path $env:TEMP "tinyclient-pack-$Profile-$sha"
    Remove-Item -Recurse -Force $packDir -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Path $packDir -Force | Out-Null
    foreach ($bin in $Binaries) {
        Copy-Item -Path (Join-Path $TargetDir $bin) -Destination (Join-Path $packDir $bin) -Force
    }
    $launcher = @"
@echo off
setlocal
set TINYCLIENT_PROFILE=$Profile
set TINYCLIENT_DIR=
start "" "%~dp0tinyclient.exe" %*
"@
    Set-Content -Path (Join-Path $packDir "launch-$Profile.cmd") -Value $launcher -Encoding ASCII
    $zipPath = Join-Path $destRoot "tinyclient-$Profile-$sha-windows-x86_64.zip"
    Remove-Item -Force $zipPath -ErrorAction SilentlyContinue
    Compress-Archive -Path (Join-Path $packDir "*") -DestinationPath $zipPath -CompressionLevel Optimal
    Remove-Item -Recurse -Force $packDir -ErrorAction SilentlyContinue
    Write-Host "Packed side-by-side preview zip: $zipPath" -ForegroundColor Green
    Write-Host "Share this zip: unzip and double-click launch-$Profile.cmd (never touches installed tinyclient)."
    exit 0
}

Stop-ProfileProcesses
New-Item -ItemType Directory -Path $StageRoot -Force | Out-Null
foreach ($bin in $Binaries) {
    Copy-Item -Path (Join-Path $TargetDir $bin) -Destination (Join-Path $StageRoot $bin) -Force
}

$ClientExe = Join-Path $StageRoot "tinyclient.exe"
$ChatdExe = Join-Path $StageRoot "chatd.exe"
$MediadExe = Join-Path $StageRoot "mediad.exe"
$LoginExe = Join-Path $StageRoot "tinyclient-login.exe"

$prev = @{
    TINYCLIENT_DIR     = $env:TINYCLIENT_DIR
    TINYCLIENT_PROFILE = $env:TINYCLIENT_PROFILE
    TINYCLIENT_CHATD   = $env:TINYCLIENT_CHATD
    TINYCLIENT_MEDIAD  = $env:TINYCLIENT_MEDIAD
    TINYCLIENT_LOGIN   = $env:TINYCLIENT_LOGIN
}
try {
    Remove-Item Env:TINYCLIENT_DIR -ErrorAction SilentlyContinue
    $env:TINYCLIENT_PROFILE = $Profile
    $env:TINYCLIENT_CHATD = $ChatdExe
    $env:TINYCLIENT_MEDIAD = $MediadExe
    $env:TINYCLIENT_LOGIN = $LoginExe

    Write-Host "Launching tinyclient [$Profile] from $StageRoot ..." -ForegroundColor Green
    $clientProc = Start-Process -FilePath $ClientExe -ArgumentList @("--profile", $Profile) -WorkingDirectory $StageRoot -PassThru
    @{ client = $clientProc.Id; profile = $Profile; dir = $StageRoot } | ConvertTo-Json | Set-Content -Path $PidFile -Encoding UTF8
    Write-Host "Running tinyclient [$Profile] (PID $($clientProc.Id)). Data dir: %APPDATA%\tinyclient-$Profile" -ForegroundColor Green
    Write-Host "Stop anytime with: .\scripts\dev-run.ps1 -Profile $Profile -Stop"
} finally {
    foreach ($k in $prev.Keys) {
        if ($null -eq $prev[$k]) {
            Remove-Item "Env:$k" -ErrorAction SilentlyContinue
        } else {
            Set-Item "Env:$k" $prev[$k]
        }
    }
}
