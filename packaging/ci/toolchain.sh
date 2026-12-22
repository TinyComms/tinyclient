#!/bin/sh
# The compiler a job builds with: the channel rust-toolchain.toml names. Rustup installs that
# toolchain on the first call in a checkout, so the version printed here is the one the job builds
# with, on a hosted runner and on a self-hosted one alike. No workflow names a version of its own.
#
#   packaging/ci/toolchain.sh [target ...]      also adds these targets to that toolchain
#
# The job stops when its runner would build with something else, because that build says nothing
# about the release: a cargo that is not rustup's never reads the file, and `RUSTUP_TOOLCHAIN` and
# `cargo +channel` skip it (#971).
set -eu

want=$(sed -n 's/^channel *= *"\(.*\)"$/\1/p' rust-toolchain.toml)
if [ -z "$want" ]; then
    echo "::error::cannot read the channel in rust-toolchain.toml" >&2
    exit 1
fi
line=$(rustc --version)             # rustc 1.100.1 (20ddd0171 2026-11-25)
have=${line#rustc }
have=${have%% *}
echo "$line; rust-toolchain.toml names $want"
if [ "$have" != "$want" ]; then
    echo "::error::this runner would build with another compiler than the $want that rust-toolchain.toml names" >&2
    exit 1
fi

for target in "$@"; do
    rustup target add "$target"
done
