#!/bin/bash
# slack-text-emoji-fetch on macOS. TinyLabHelper sends keys to the app process; lab recording
# captures only the app window.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
if command -v python3 >/dev/null 2>&1; then
    exec python3 "$HERE/drive.py" macos
fi
echo "python3 is not on PATH" >&2
exit 1
