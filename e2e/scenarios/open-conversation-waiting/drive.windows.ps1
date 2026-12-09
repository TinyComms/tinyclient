# open-conversation-waiting on Windows. Runs ON the machine (e2e/lab/platforms/windows.py):
# drive.py starts chatd and the window on an isolated TINYCLIENT_DIR and reads the window's own
# pixels; nothing here adds to that.
$ErrorActionPreference = "Stop"
python "$PSScriptRoot\drive.py" windows
exit $LASTEXITCODE
