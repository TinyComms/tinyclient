# medium-weight-text, Windows. Runs inside the console session of a lab host, with a recorder
# already filming. Starts chatd on a scratch TINYCLIENT_DIR with no accounts, opens the window on
# the sign-in page and reads how heavy each network row's "Sign in" label (13 px Medium) is drawn
# against the network's name (13 px Semibold), in weight.py. Segoe UI has no 500: before the fix
# Medium was Regular thickened in place, heavier than Semibold, and its letters ran into each other. One JSON line per step into $E2E_OUT\steps.jsonl. Exits 0 only if every step held.
# Env: E2E_T0 (unix seconds when the recording began), E2E_OUT, E2E_APP_DIR (tinyclient.exe, chatd.exe),
# E2E_SRC_DIR (the source tree, for scripts\e2e\win-window.ps1).
$ErrorActionPreference = 'Stop'
$T0 = [double]::Parse($env:E2E_T0, [Globalization.CultureInfo]::InvariantCulture)
$Out = $env:E2E_OUT
$AppDir = $env:E2E_APP_DIR
$WinWindow = Join-Path $env:E2E_SRC_DIR 'scripts\e2e\win-window.ps1'
$Data = Join-Path (Split-Path $Out -Parent) 'tinyclient-data'
$utf8 = New-Object System.Text.UTF8Encoding($false)
$StepsFile = Join-Path $Out 'steps.jsonl'
$failed = $false
$started = @()   # PIDs this driver started: the only ones it ever stops
# Medium over Semibold, stroke for stroke: 1.31 for the thickened Regular, 0.63 for Segoe UI
# Variable's 500 (Windows 11), and lower for plain Regular (Windows 10), measured at 100%.
$Limit = 1.0

function Now { [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() / 1000.0 }
function Step([string]$words, [bool]$ok, [string]$shot = '') {
    $line = [ordered]@{ t = [math]::Round((Now) - $T0, 1); step = $words; ok = $ok }
    if ($shot) { $line.shot = $shot }
    [IO.File]::AppendAllText($StepsFile, (($line | ConvertTo-Json -Compress) + "`n"), $utf8)
    Write-Host ("[{0,6:N1}s] {1}: {2}" -f $line.t, $(if ($ok) { 'ok    ' } else { 'FAILED' }), $words)
    if (-not $ok) { $script:failed = $true }
}
function Win([string]$action, [hashtable]$more = @{}) {
    $args = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $WinWindow, '-ProcessId', $script:App.Id, '-Action', $action)
    foreach ($k in $more.Keys) { $args += "-$k"; $args += "$($more[$k])" }
    & powershell.exe @args 2>&1 | Out-String
}
function Answers {
    $p = Start-Process -Wait -PassThru -WindowStyle Hidden -FilePath (Join-Path $AppDir 'tinyclient.exe') -ArgumentList '--text' `
        -RedirectStandardOutput (Join-Path $Out 'inbox.txt') -RedirectStandardError (Join-Path $Out 'inbox.err.txt')
    $p.ExitCode -eq 0
}
function Stop-Mine {
    foreach ($id in $script:started) { Stop-Process -Id $id -Force -ErrorAction SilentlyContinue }
}
# What the app takes from Windows and draws differently: High Contrast (the app turns its own on,
# and no preference turns it off) and font smoothing (ClearType or grayscale).
function Host-Rendering {
    Add-Type -Namespace E2E -Name Spi -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SystemParametersInfoW(uint action, uint param, ref int value, uint ini);
[DllImport("user32.dll")] public static extern bool SystemParametersInfoW(uint action, uint param, int[] value, uint ini);
'@
    $smoothing = 0; $type = 0
    [void][E2E.Spi]::SystemParametersInfoW(0x004A, 0, [ref]$smoothing, 0)   # SPI_GETFONTSMOOTHING
    [void][E2E.Spi]::SystemParametersInfoW(0x200A, 0, [ref]$type, 0)        # SPI_GETFONTSMOOTHINGTYPE
    $hc = [int[]]@(16, 0, 0, 0)                                             # HIGHCONTRASTW, 64-bit layout
    [void][E2E.Spi]::SystemParametersInfoW(0x0042, 16, $hc, 0)              # SPI_GETHIGHCONTRAST
    [pscustomobject]@{
        smoothing     = if ($smoothing -eq 0) { 'off' } elseif ($type -eq 2) { 'ClearType' } else { 'grayscale' }
        high_contrast = ($hc[1] -band 1) -ne 0
    }
}

try {
    Remove-Item -Recurse -Force $Data -ErrorAction SilentlyContinue
    New-Item -ItemType Directory -Force $Data | Out-Null
    $env:TINYCLIENT_DIR = $Data
    # weight.py reads dark text on the light card, so the profile is Light (Paper) whatever the
    # host's Windows theme, as shell.prefs holds it (tab separated), before the window opens.
    [IO.File]::WriteAllText((Join-Path $Data 'shell.prefs'), "appearance`tlight`nlight_theme`tpaper`n", $utf8)
    $hostDraw = Host-Rendering
    Step ("the host draws with font smoothing {0} and Windows High Contrast {1}" -f $hostDraw.smoothing,
        $(if ($hostDraw.high_contrast) { 'on: the app follows it, so the Paper theme cannot be measured' } else { 'off' })) (-not $hostDraw.high_contrast)
    if ($hostDraw.high_contrast) { throw 'Windows High Contrast is on' }
    $chatd = Start-Process -PassThru -WindowStyle Hidden -FilePath (Join-Path $AppDir 'chatd.exe') -WorkingDirectory $Data `
        -RedirectStandardOutput (Join-Path $Out 'chatd.out.log') -RedirectStandardError (Join-Path $Out 'chatd.err.log')
    $started += $chatd.Id
    $ready = $false
    for ($i = 0; $i -lt 90 -and -not $chatd.HasExited; $i++) {
        if (Answers) { $ready = $true; break }
        Start-Sleep -Seconds 1
    }
    Step 'chatd answers on a profile with no accounts' $ready
    if (-not $ready) { throw 'chatd never answered' }

    $script:App = Start-Process -PassThru -FilePath (Join-Path $AppDir 'tinyclient.exe') -WorkingDirectory $Data
    $started += $script:App.Id
    $shown = $false
    for ($i = 0; $i -lt 60 -and -not $script:App.HasExited; $i++) {
        try { Win 'max' | Out-Null; $shown = $true; break } catch { Start-Sleep -Seconds 1 }
    }
    if ($shown) { Win 'front' | Out-Null; Start-Sleep -Seconds 4 }
    $shot = 'signin.png'
    if ($shown) { Win 'shot' @{ Path = (Join-Path $Out $shot) } | Out-Null }
    Step 'the sign-in page is on screen' $shown $shot
    if (-not $shown) { throw 'no window' }

    # Through cmd, so that under 'Stop' Python's traceback is read as text and not thrown at its first line.
    $read = & cmd /c "python `"$(Join-Path $PSScriptRoot 'weight.py')`" --json `"$(Join-Path $Out $shot)`" 2>&1" | Out-String
    Write-Host $read.Trim()
    $weights = $null
    try { $weights = $read | ConvertFrom-Json } catch { }
    Step 'the network names and their Sign in labels are found' ($null -ne $weights) $shot
    if ($null -eq $weights) { throw "weight.py could not read the window: $(($read.Trim() -split "`n")[-1].Trim())" }
    $ratio = [double]$weights.ratio
    $words = [string]::Format([Globalization.CultureInfo]::InvariantCulture,
        'Medium Sign in labels draw {0:N2}x as heavy as the Semibold names, under {1:N2}', $ratio, $Limit)
    Step $words ($ratio -lt $Limit) $shot
} catch {
    Step "driver error: $($_.Exception.Message)" $false
} finally {
    # The app stops chatd only when it started it itself, so chatd is stopped by its PID after.
    if ($script:App -and -not $script:App.HasExited) {
        $null = $script:App.CloseMainWindow()
        $done = $script:App.WaitForExit(15000)
        $code = if ($done) { $script:App.ExitCode } else { -1 }
        Step ("app quits cleanly (closing the window, exit {0})" -f $code) ($done -and $code -eq 0)
    }
    Copy-Item (Join-Path $Data 'logs') (Join-Path $Out 'logs') -Recurse -ErrorAction SilentlyContinue
    Stop-Mine
}
if ($failed) { exit 1 }
exit 0
