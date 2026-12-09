#!/usr/bin/env bash
# open-conversation-waiting on Linux. Runs on tiny-linux (e2e/lab/platforms/linux.py), on its
# X11 display at 1280x800; drive.py starts chatd and the window on an isolated TINYCLIENT_DIR
# and reads the window's own pixels. The display is DISPLAY=:0 as the lab sets it.
set -euo pipefail
python3 "$(dirname "$0")/drive.py" linux
