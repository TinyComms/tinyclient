#!/usr/bin/env bash
# mattermost-thread-page-counts on Linux. The lab runs this with bash while ffmpeg films the display.
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
exec python3 "$HERE/drive.py"
