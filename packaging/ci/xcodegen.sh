#!/bin/sh
# XcodeGen's own release, on the PATH of the steps after this one. Homebrew has no bottle for the
# Intel Macs these jobs run on, so `brew install` compiled it, cloning its dependencies each time.
set -eu

version=2.49.1
sum=85a9fc411a8d0c1679093b9cd56f6cc4d6b360758eb8a0819cc730e10730f63b

cd "$RUNNER_TEMP"
curl -fsSL --retry 5 --retry-all-errors --max-time 120 -o xcodegen.zip \
    "https://github.com/yonaskolb/XcodeGen/releases/download/$version/xcodegen.zip"
echo "$sum  xcodegen.zip" | shasum -a 256 -c -
unzip -q -o xcodegen.zip
xcodegen/bin/xcodegen --version
echo "$RUNNER_TEMP/xcodegen/bin" >> "$GITHUB_PATH"
