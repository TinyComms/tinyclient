#!/bin/sh
# The compiler a job builds with: the dated version rust-toolchain.toml names (`channel = "1.x.y"`).
# Rustup installs that toolchain on the first call in a checkout, so the version printed here is
# the one the job builds with, on a hosted runner and on a self-hosted one alike. No workflow
# names a version of its own.
#
#   packaging/ci/toolchain.sh [target ...]      also adds these targets to that toolchain
#
# The job stops when its runner would build with something else, because that build says nothing
# about the release: a cargo that is not rustup's never reads the file, and `RUSTUP_TOOLCHAIN` and
# `cargo +channel` skip it (#971). The error says what the runner has, so that the cause can be
# read: no rustc, a rustc that is not rustup's, an old rustup, or another version. A channel that
# is not a dated version (`stable`, `nightly-2026-01-01`) cannot be checked against what rustc
# prints, so it is refused as well.
set -eu

want=$(sed -n 's/^channel *= *"\(.*\)"$/\1/p' rust-toolchain.toml)
if [ -z "$want" ]; then
    echo "::error::cannot read the channel in rust-toolchain.toml" >&2
    exit 1
fi
if ! command -v rustc >/dev/null 2>&1; then
    echo "::error::no rustc on this runner; rustup's proxy has to be on the PATH" >&2
    exit 1
fi
line=$(rustc --version)             # rustc 1.100.1 (20ddd0171 2026-11-25)
have=${line#rustc }
have=${have%% *}
echo "$line; rust-toolchain.toml names $want"
if [ "$have" != "$want" ]; then
    echo "::error::this runner would build with another compiler than the $want that rust-toolchain.toml names" >&2
    echo "rustc is $(command -v rustc)" >&2
    echo "RUSTUP_TOOLCHAIN is ${RUSTUP_TOOLCHAIN-unset}, RUSTC is ${RUSTC-unset}, CARGO_BUILD_RUSTC is ${CARGO_BUILD_RUSTC-unset}" >&2
    if command -v rustup >/dev/null 2>&1; then
        rustup --version >&2
        rustup show active-toolchain >&2 || true
    else
        echo "rustup is not on the PATH" >&2
    fi
    exit 1
fi

for target in "$@"; do
    rustup target add "$target"
done
