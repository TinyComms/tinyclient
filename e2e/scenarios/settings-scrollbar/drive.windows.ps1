$ErrorActionPreference = 'Stop'
$driver = Join-Path $PSScriptRoot 'settings.py'
if (Get-Command py -ErrorAction SilentlyContinue) {
    & py -3 $driver
} else {
    & python $driver
}
exit $LASTEXITCODE
