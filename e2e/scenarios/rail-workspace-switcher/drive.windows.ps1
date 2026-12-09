$ErrorActionPreference = 'Stop'
python "$PSScriptRoot\drive.py" windows
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
