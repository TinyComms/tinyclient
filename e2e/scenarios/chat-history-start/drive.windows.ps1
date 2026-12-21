$ErrorActionPreference = 'Stop'
$driver = Join-Path $PSScriptRoot 'drive.py'
if (Get-Command py -ErrorAction SilentlyContinue) {
    & py -3 -B $driver
} else {
    & python -B $driver
}
exit $LASTEXITCODE
