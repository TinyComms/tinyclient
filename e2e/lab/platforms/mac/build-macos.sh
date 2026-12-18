#!/bin/sh
# On the Mac. Builds the macOS app of one SHA the way a release does (release profile, gui +
# chatd + mediad + login) and assembles tinyclient.app with packaging/bundle.sh. A scenario
# that asks for `"build": "gui-shot"` passes FLAVOUR=gui-shot: a debug build of the window's
# `--shot` harness, bundled the same way.
#   env: SRC_TAR (git archive of the SHA), RUN (name of this run's folder under /tmp/tiny-lab-runs),
#        FLAVOUR (release default, or gui-shot)
set -eu
. "$HOME/tiny-lab/lib.sh"
lock
started=$(now)
sync_src "$SRC_TAR"
cd "$LAB/src"
mkdir -p "$RUNS"
if [ "${FLAVOUR:-release}" = gui-shot ]; then
    if ! nice -n 10 cargo build -j "${JOBS:-6}" --manifest-path Cargo.toml --target-dir "$LAB/target" \
        -p tinyclient --features tinyclient/gui-shot -p chatd -p mediad -p login >"$RUNS/$RUN.build.log" 2>&1; then
        tail -n 40 "$RUNS/$RUN.build.log"; echo "lab: cargo build failed" >&2; exit 1
    fi
    tail -n 3 "$RUNS/$RUN.build.log"
    # The source's bundle.sh knows only `release`; lay the debug binaries out that way so the
    # same bundle (Info.plist, icon, sounds, signing) is built from the gui-shot executables.
    stage=$LAB/gui-shot-target
    rm -rf "$stage"; mkdir -p "$stage/release"
    for name in tinyclient chatd mediad tinyclient-login; do
        cp "$LAB/target/debug/$name" "$stage/release/$name"
    done
    TARGET_DIR=$stage sh packaging/bundle.sh --no-build >/dev/null
    src_app=$stage/release/tinyclient.app
else
    if ! nice -n 10 cargo build --release -j "${JOBS:-6}" --manifest-path Cargo.toml --target-dir "$LAB/target" \
        -p tinyclient --features tinyclient/gui -p chatd -p mediad -p login >"$RUNS/$RUN.build.log" 2>&1; then
        tail -n 40 "$RUNS/$RUN.build.log"; echo "lab: cargo build failed" >&2; exit 1
    fi
    tail -n 3 "$RUNS/$RUN.build.log"
    TARGET_DIR=$LAB/target sh packaging/bundle.sh --no-build >/dev/null
    src_app=$LAB/target/release/tinyclient.app
fi
rm -rf "$RUNS/$RUN"; mkdir -p "$RUNS/$RUN"
ditto "$src_app" "$RUNS/$RUN/tinyclient.app"
echo "BINARY_SHA256=$(shasum -a 256 "$RUNS/$RUN/tinyclient.app/Contents/MacOS/tinyclient" | cut -d' ' -f1)"
echo "BUILD_SECONDS=$(perl -e "printf '%.1f', $(now) - $started")"
