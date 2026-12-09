#!/usr/bin/env bash
# open-conversation-waiting on macOS, under run-macos.sh: E2E_HELPER is TinyLabHelper, the only
# thing with Screen Recording on the Mac, so the window (and only it) is read through it.
set -euo pipefail
python3 "$(dirname "$0")/drive.py" macos
