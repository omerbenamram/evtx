#!/bin/bash
set -e -o pipefail

# Function to determine the default target
get_default_target() {
    case "$(uname -sm)" in
    "Darwin x86_64") echo "x86_64-apple-darwin" ;;
    "Darwin arm64") echo "aarch64-apple-darwin" ;;
    "Linux x86_64") echo "x86_64-unknown-linux-gnu" ;;
    "Linux aarch64") echo "aarch64-unknown-linux-gnu" ;;
    *) echo "unknown" ;;
    esac
}

echo "Cleaning up previous profile data"
rm -rf /tmp/pgo-data

# Use the provided TARGET or default to the current machine's target
TARGET=${TARGET:-$(get_default_target)}

if [ "$TARGET" = "unknown" ]; then
    echo "Error: Unable to determine default target. Please specify TARGET explicitly."
    exit 1
fi

echo "Using target: $TARGET"

# llvm-profdata must match rustc's LLVM, so the one of rustup's llvm-tools component comes first.
LLVM_TOOLS="$(rustc --print sysroot)/lib/rustlib/$(rustc -vV | sed -n 's/host: //p')/bin"
if [ -x "$LLVM_TOOLS/llvm-profdata" ]; then
    PATH="$LLVM_TOOLS:$PATH"
fi

echo "Using llvm-profdata version: $(llvm-profdata --version)"
echo "Using llvm-profdata at: $(which llvm-profdata)"

# Both builds are this command, with different RUSTFLAGS and nothing else. A profile names each
# function by its symbol, and the symbols of a crate change with its features: a profile from a
# build with other features matches no function of `evtx`.
build() {
    RUSTFLAGS="$1" cargo build --release --bin evtx_dump --target "$TARGET"
}

echo "Building binary for instrumented run"
build "-Cprofile-generate=/tmp/pgo-data"

# Some samples are damaged on purpose. evtx_dump writes what it can read of such a log and
# exits with status 3, which is a good profiling run. Any other failure stops the build.
profile_run() {
    local status=0 errors
    errors=$(./target/$TARGET/release/evtx_dump "$@" 2>&1 1>/dev/null) || status=$?
    if [ "$status" -ne 0 ] && [ "$status" -ne 3 ]; then
        echo "$errors" >&2
        echo "Error: evtx_dump $* exited with status $status" >&2
        exit "$status"
    fi
}

echo "Running instrumented binary"
find samples -name "*.evtx" -print0 | while IFS= read -r -d '' i; do
    echo "Processing $i"
    profile_run -t 1 -o json "$i"
    profile_run -t 1 -o xml "$i"
    profile_run -t 8 -o json "$i"
done

echo "Merging profile data"
llvm-profdata merge -o /tmp/pgo-data/merged.profdata /tmp/pgo-data

# LLVM says nothing about a function that the profile does not name, unless it is asked to warn.
# It also warns about a function whose body differs from the one that was profiled. Cargo shows
# these warnings for the packages of this repository only, not for the other dependencies.
#
# A profile from a build with other features gave 3,041 warnings on Linux x86-64 and 3,072 on
# macOS on Apple silicon: one for each function. A profile that matches gave none on Linux and
# 130 on macOS. Those 130 are functions that `evtx_dump` never runs, such as
# `EvtxRecord::into_xml`. Some of them are the copies of generic functions that the compiler
# makes in the `evtx` crate: `evtx_dump` runs the copies that the compiler makes in its own
# crate. The profile from macOS does not name a function that never runs, and the profile from
# Linux names it with a count of zero. The limit below sits between a profile that matches and
# one that does not. A count of 0 is trusted: if a new toolchain words the warnings differently,
# a profile that does not match looks fine here.
echo "Building binary with profile data"
build "-Cprofile-use=/tmp/pgo-data/merged.profdata -Cllvm-args=-pgo-warn-missing-function" \
    2>&1 | tee /tmp/pgo-data/build.log
unmatched=$(grep -c -e "no profile data available for function" \
    -e "function control flow change detected" /tmp/pgo-data/build.log) || true
case "$unmatched" in
'' | *[!0-9]*) unmatched=unknown ;;
esac
echo "Functions that the profile does not match: $unmatched"
if [ "$unmatched" = unknown ] || [ "$unmatched" -gt 1000 ]; then
    echo "The profile does not match this build, so the binary is not optimized with it." >&2
    # The release publishes the binary all the same. CI sets this, and fails.
    if [ -n "$REQUIRE_PROFILE_MATCH" ]; then
        exit 1
    fi
fi

echo "PGO-optimized binary written to: ./target/$TARGET/release/evtx_dump"
