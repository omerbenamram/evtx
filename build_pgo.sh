#!/bin/bash
set -e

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

# Both builds get the same features. A profile names each function by its symbol, and the symbols
# of a crate change with its features. A profile from a build with other features matches no
# function of `evtx`, and the second build is then no faster than one without a profile.
FEATURES="fast-alloc,wevt_templates"

echo "Building binary for instrumented run"
RUSTFLAGS="-Cprofile-generate=/tmp/pgo-data" \
    cargo build --release --bin evtx_dump --target $TARGET --features "$FEATURES"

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

echo "Building binary with profile data"
RUSTFLAGS="-Cprofile-use=/tmp/pgo-data/merged.profdata" \
    cargo build --release --bin evtx_dump --target $TARGET --features "$FEATURES"

echo "PGO-optimized binary written to: ./target/$TARGET/release/evtx_dump"
