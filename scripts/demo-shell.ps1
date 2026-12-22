<#
.SYNOPSIS
    Launch an isolated, interactive tinyclient UI polish demo shell with fake chats,
    a mocked Tiny server ("Night Shift"), live activity, and simulated calls/video/screen share.

.DESCRIPTION
    Runs chatd with --seed-demo=live,calls against a dedicated scratch TINYCLIENT_DIR so it
    never touches your real tinyclient account, database, or running app instance.

.PARAMETER Rebuild
    Force cargo build of chatd, mediad, and tinyclient (--features gui) before launching.

.PARAMETER Reset
    Wipe the scratch demo directory before reseeding.

.PARAMETER Variants
    Extra --seed-demo variants to combine with live,calls (e.g. "expired", "many", "attention", "reconnecting").

.PARAMETER Stop
    Stop any running demo chatd/tinyclient processes for this scratch directory and exit.

.EXAMPLE
    .\scripts\demo-shell.ps1
    .\scripts\demo-shell.ps1 -Rebuild
    .\scripts\demo-shell.ps1 -Variants "expired,attention"
    .\scripts\demo-shell.ps1 -Stop
#>
param(
    [switch]$Rebuild,
    [switch]$Reset,
    [string]$Variants = "",
    [switch]$Stop,
    [switch]$Wait
)

$ErrorActionPreference = "Stop"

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
$TargetDir = Join-Path $CargoTargetRoot "debug"
$BuildChatdExe = Join-Path $TargetDir "chatd.exe"
$BuildMediadExe = Join-Path $TargetDir "mediad.exe"
$BuildClientExe = Join-Path $TargetDir "tinyclient.exe"
$DemoDir = Join-Path $env:TEMP "tinyclient-ui-polish-demo"
$DemoBinDir = Join-Path $DemoDir "bin"
$DemoNextDir = Join-Path $DemoDir "bin-next"
$ChatdExe = Join-Path $DemoBinDir "chatd.exe"
$MediadExe = Join-Path $DemoBinDir "mediad.exe"
$ClientExe = Join-Path $DemoBinDir "tinyclient.exe"
$PidFile = Join-Path $DemoDir "demo-pids.json"

function Stop-DemoProcesses {
    if (Test-Path $PidFile) {
        try {
            $saved = Get-Content $PidFile -Raw | ConvertFrom-Json
            foreach ($procId in @($saved.client, $saved.chatd)) {
                if ($procId) {
                    $p = Get-Process -Id $procId -ErrorAction SilentlyContinue
                    if ($p) {
                        Stop-Process -Id $procId -Force -ErrorAction SilentlyContinue
                    }
                }
            }
        } catch {}
        Remove-Item $PidFile -Force -ErrorAction SilentlyContinue
    }
    # Also clean up any leftover demo processes running from $DemoBinDir or chatd with --seed-demo.
    try {
        Get-CimInstance Win32_Process -Filter "Name = 'chatd.exe' OR Name = 'mediad.exe' OR Name = 'tinyclient.exe'" | ForEach-Object {
            $inDemoBin = $_.ExecutablePath -and $_.ExecutablePath.StartsWith($DemoBinDir, [System.StringComparison]::OrdinalIgnoreCase)
            $isSeedChatd = ($_.Name -eq 'chatd.exe') -and $_.CommandLine -and ($_.CommandLine -like "*--seed-demo*")
            if ($inDemoBin -or $isSeedChatd) {
                Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            }
        }
    } catch {}
    Start-Sleep -Milliseconds 200
    $sock = Join-Path $DemoDir "chat.sock"
    if (Test-Path $sock) {
        Remove-Item $sock -Force -ErrorAction SilentlyContinue
    }
}

Stop-DemoProcesses

if ($Stop) {
    Write-Host "Stopped demo shell processes."
    exit 0
}

if ($Reset -and (Test-Path $DemoDir)) {
    Remove-Item $DemoDir -Recurse -Force -ErrorAction SilentlyContinue
}
New-Item -ItemType Directory -Path $DemoDir -Force | Out-Null

# Promote any freshly staged binaries waiting in bin-next\ (dropped while the previous window was open).
if ((Test-Path $DemoNextDir) -and -not $Rebuild) {
    New-Item -ItemType Directory -Path $DemoBinDir -Force | Out-Null
    Get-ChildItem -Path $DemoNextDir -File | ForEach-Object {
        Move-Item -Path $_.FullName -Destination (Join-Path $DemoBinDir $_.Name) -Force
    }
    Remove-Item -Path $DemoNextDir -Recurse -Force -ErrorAction SilentlyContinue
}

$stagedMissing = -not (Test-Path $ChatdExe) -or -not (Test-Path $MediadExe) -or -not (Test-Path $ClientExe)
$needsBuild = $Rebuild -or ($stagedMissing -and (-not (Test-Path $BuildChatdExe) -or -not (Test-Path $BuildMediadExe) -or -not (Test-Path $BuildClientExe)))
if ($needsBuild) {
    # Prefer the installed windows-gnu toolchain when MSVC Build Tools are absent: the version
    # rust-toolchain.toml names, so that this builds with the same compiler as everything else.
    $toolchainArgs = @()
    $hasMsvc = (Test-Path "C:\Program Files\Microsoft Visual Studio") -or (Test-Path "C:\Program Files (x86)\Microsoft Visual Studio") -or $env:LIB
    if (-not $hasMsvc) {
        $channel = (Select-String -Path (Join-Path $RepoRoot "rust-toolchain.toml") -Pattern '^channel = "(.*)"').Matches[0].Groups[1].Value
        $gnu = "$channel-x86_64-pc-windows-gnu"
        $toolchains = (& rustup toolchain list 2>$null) -join "`n"
        if ($toolchains -match [regex]::Escape($gnu)) {
            $toolchainArgs = @("+$gnu")
        } else {
            Write-Warning "Rust $gnu is not installed, so cargo builds with the compiler rust-toolchain.toml names, for the MSVC host, and linking may fail. Install it once: rustup toolchain install $gnu --force-non-host"
        }
    }
    Write-Host "Building chatd, mediad, and tinyclient (gui) into $TargetDir ..." -ForegroundColor Cyan
    Push-Location $RepoRoot
    try {
        & cargo @toolchainArgs build -p chatd -p mediad -p tinyclient --features tinyclient/gui
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
}

# Stage binaries into $DemoDir\bin so running the demo never locks the shared cargo target dir
# and subsequent launches stay pinned to this worktree's build until -Rebuild is passed.
if ($needsBuild -or $stagedMissing) {
    New-Item -ItemType Directory -Path $DemoBinDir -Force | Out-Null
    foreach ($binName in @("chatd.exe", "mediad.exe", "tinyclient.exe")) {
        $src = Join-Path $TargetDir $binName
        $dst = Join-Path $DemoBinDir $binName
        Copy-Item -Path $src -Destination $dst -Force
    }
    $tinyDll = Join-Path $TargetDir "tinyclient.dll"
    if (Test-Path $tinyDll) {
        Copy-Item -Path $tinyDll -Destination (Join-Path $DemoBinDir "tinyclient.dll") -Force
    }
}

$seedModes = @("live", "calls")
if (-not [string]::IsNullOrWhiteSpace($Variants)) {
    foreach ($v in ($Variants -split ",")) {
        $trimmed = $v.Trim()
        if ($trimmed -and ($seedModes -notcontains $trimmed)) {
            $seedModes += $trimmed
        }
    }
}
$seedArg = "--seed-demo=" + ($seedModes -join ",")

$prevDir = $env:TINYCLIENT_DIR
$prevChatd = $env:TINYCLIENT_CHATD
$prevMediad = $env:TINYCLIENT_MEDIAD

try {
    $env:TINYCLIENT_DIR = $DemoDir
    $env:TINYCLIENT_CHATD = $ChatdExe
    $env:TINYCLIENT_MEDIAD = $MediadExe

    $chatdLog = Join-Path $DemoDir "chatd-stderr.log"
    Write-Host "Starting demo chatd ($seedArg) in $DemoDir ..." -ForegroundColor Cyan
    $chatdProc = Start-Process -FilePath $ChatdExe `
        -ArgumentList @($seedArg) `
        -WorkingDirectory $RepoRoot `
        -RedirectStandardError $chatdLog `
        -WindowStyle Hidden `
        -PassThru

    # On Windows, ChatStream uses a named pipe derived from chat.sock (not a regular file on disk),
    # so probe readiness by waiting for `tinyclient.exe --text` to answer cleanly.
    $deadline = (Get-Date).AddSeconds(30)
    $ready = $false
    while (-not $ready) {
        if ($chatdProc.HasExited) {
            $errText = if (Test-Path $chatdLog) { Get-Content $chatdLog -Raw } else { "" }
            throw "chatd exited early (code $($chatdProc.ExitCode)).`n$errText"
        }
        if ((Get-Date) -gt $deadline) {
            throw "Timed out waiting for demo chatd to accept IPC connections in $DemoDir"
        }
        $probe = Start-Process -FilePath $ClientExe `
            -ArgumentList @("--text") `
            -WorkingDirectory $RepoRoot `
            -RedirectStandardOutput (Join-Path $DemoDir "probe.out") `
            -RedirectStandardError (Join-Path $DemoDir "probe.err") `
            -WindowStyle Hidden `
            -Wait `
            -PassThru
        if ($probe.ExitCode -eq 0) {
            $ready = $true
        } else {
            Start-Sleep -Milliseconds 250
        }
    }

    Write-Host "Launching tinyclient demo shell..." -ForegroundColor Green
    $clientProc = Start-Process -FilePath $ClientExe `
        -WorkingDirectory $RepoRoot `
        -PassThru

    @{ chatd = $chatdProc.Id; client = $clientProc.Id; dir = $DemoDir } |
        ConvertTo-Json |
        Set-Content -Path $PidFile -Encoding UTF8

    Write-Host ""
    Write-Host "Demo shell is running! (chatd PID $($chatdProc.Id), tinyclient PID $($clientProc.Id))" -ForegroundColor Green
    Write-Host "Scratch dir: $DemoDir"
    Write-Host ""
    Write-Host "In-chat demo triggers (type in any chat composer):" -ForegroundColor Yellow
    Write-Host "  /ring                       - Trigger an incoming call ring (or waiting call strip)"
    Write-Host "  /call-state poor            - Switch active call to poor link / health warnings"
    Write-Host "  /call-state reconnecting    - Switch active call to Reconnecting"
    Write-Host "  /call-state e2ee-changed    - Show E2EE safety-number changed warning"
    Write-Host "  /call-state muted-talking   - Trigger muted-while-talking banner"
    Write-Host "  /call-state failed          - Show connection-lost failed call dock"
    Write-Host "  /call-state good            - Return active call to healthy state"
    Write-Host "  /typing                     - Show live typing indicator for 6 seconds"
    Write-Host "  /incoming [text]            - Deliver a simulated incoming message / @mention"
    Write-Host "  /deploy staging             - Post an interactive bot card with buttons"
    Write-Host ""
    Write-Host "Stop anytime with: .\scripts\demo-shell.ps1 -Stop"

    if ($Wait) {
        Wait-Process -Id $clientProc.Id -ErrorAction SilentlyContinue
        Stop-DemoProcesses
    }
} finally {
    $env:TINYCLIENT_DIR = $prevDir
    $env:TINYCLIENT_CHATD = $prevChatd
    $env:TINYCLIENT_MEDIAD = $prevMediad
}
