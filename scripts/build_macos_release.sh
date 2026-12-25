#!/bin/bash
# Builds the macOS release binaries of evtx_dump for the targets given, into dist/.
#
# release.yml runs this on GitHub's Macs, one target on each. RELEASING.md says when to run it on
# another Mac. A Mac with Apple silicon builds both targets: Rosetta runs the Intel build for its
# profile.
set -euo pipefail

# The toolchain of every release build, unless the caller names another.
RUSTUP_TOOLCHAIN=${RUSTUP_TOOLCHAIN:-$(sed -n 's/^  RUST_TOOLCHAIN: //p' .github/workflows/release.yml)}
if [ -z "$RUSTUP_TOOLCHAIN" ]; then
    echo "Error: .github/workflows/release.yml names no RUST_TOOLCHAIN." >&2
    exit 1
fi
export RUSTUP_TOOLCHAIN MACOSX_DEPLOYMENT_TARGET=10.12

targets=$(IFS=,; echo "$*")
rustup toolchain install "$RUSTUP_TOOLCHAIN" --no-self-update --component llvm-tools --target "$targets"

version="v$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
mkdir -p dist
for target in "$@"; do
    TARGET=$target ./build_pgo.sh
    cp "target/$target/release/evtx_dump" "dist/evtx_dump-$version-$target"
done
