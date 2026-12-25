#!/bin/bash
set -e -o pipefail

# Builds evtx_dump twice: the first build dumps the samples and records a profile, and the second is
# optimized with that profile. The release builds every binary with this script. It runs on Linux, on
# macOS, and on Windows in Git Bash.
#
# TARGET is the target to build for, by default this machine's. This machine must be able to run
# its programs.

HOST=$(rustc --print host-tuple)
TARGET=${TARGET:-$HOST}
echo "Using target: $TARGET"

# The profile is kept in the build folder of this checkout. In one folder for the whole machine,
# such as /tmp, two checkouts that build at the same time share it: each run deletes the folder
# when it starts, and each binary is built from a mix of both profiles.
#
# rustc and evtx_dump are Windows programs in Git Bash, and do not know its paths.
PGO_DATA=$PWD/target/$TARGET/pgo-data
if command -v cygpath >/dev/null; then
    PGO_DATA=$(cygpath -m "$PGO_DATA")
fi

echo "Cleaning up previous profile data"
rm -rf "$PGO_DATA"

# llvm-profdata must match rustc's LLVM, so rustup's llvm-tools component is used when it is there.
PROFDATA="$(rustc --print sysroot)/lib/rustlib/$HOST/bin/llvm-profdata"
if [ ! -x "$PROFDATA" ]; then
    PROFDATA=llvm-profdata
fi

echo "Using llvm-profdata version: $("$PROFDATA" --version)"
echo "Using llvm-profdata at: $PROFDATA"

# Both builds are this command, with different flags for rustc and nothing else. A profile names
# each function by its symbol, and the symbols of a crate change with its features: a profile from
# a build with other features matches no function of `evtx`.
#
# Each argument is one flag. Cargo splits RUSTFLAGS at spaces, and on Windows the folder of the
# profile can have a space in its name, so the flags go in CARGO_ENCODED_RUSTFLAGS, which Cargo
# splits at the byte 0x1f.
build() {
    local IFS=$'\x1f'
    CARGO_ENCODED_RUSTFLAGS="$*" cargo build --release --bin evtx_dump --target "$TARGET"
}

echo "Building binary for instrumented run"
# -instrprof-atomic-counter-update-all makes each addition to a counter atomic. The run on 8
# threads below adds to the same counters from every thread. Without the flag some additions are
# lost by chance, so two builds of the same code get different profiles and differ in speed.
build "-Cprofile-generate=$PGO_DATA" "-Cllvm-args=-instrprof-atomic-counter-update-all"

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

# The compiler builds for size the code that no run here reaches. A mode of evtx_dump that has hot
# code of its own needs a run of its own.
echo "Running instrumented binary"
find samples -name "*.evtx" -print0 | while IFS= read -r -d '' i; do
    echo "Processing $i"
    profile_run -t 1 -o json "$i"
    profile_run -t 1 -o xml "$i"
    # The flag has code of its own for the attributes, and with it more records are rendered
    # from their tree.
    profile_run -t 1 -o json --separate-json-attributes "$i"
    # This run reaches the code that shares the work between threads.
    profile_run -t 8 -o json "$i"
done

# LLVM reads a % in the folder's path as a pattern, such as %p for the id of the process, and the
# instrumented program then writes its counts to another folder.
if [ -z "$(find "$PGO_DATA" -name '*.profraw' 2>/dev/null)" ]; then
    echo "Error: the instrumented evtx_dump wrote no profile to $PGO_DATA" >&2
    echo "A % in the path of this checkout causes that: LLVM reads it as a pattern." >&2
    exit 1
fi

echo "Merging profile data"
"$PROFDATA" merge -o "$PGO_DATA/merged.profdata" "$PGO_DATA"

# LLVM says nothing about a function that the profile does not name, unless it is asked to warn.
# It also warns about a function whose body differs from the one that was profiled. Cargo shows
# these warnings for the packages of this repository only, not for the other dependencies.
#
# A profile from a build with other features gave 3,041 warnings on Linux x86-64 and 3,072 on
# macOS on Apple silicon: one for each function. A profile that matches gave none on Linux and
# Windows, and 130 on macOS. Those 130 are functions that `evtx_dump` never runs, such as
# `EvtxRecord::into_xml`. Some of them are the copies of generic functions that the compiler
# makes in the `evtx` crate: `evtx_dump` runs the copies that the compiler makes in its own
# crate. The profile from macOS does not name a function that never runs, and the others name it
# with a count of zero. The limit below sits between a profile that matches and one that does
# not. A count of 0 is trusted: if a new toolchain words the warnings differently, a profile that
# does not match looks fine here.
#
# The limit needs the system's linker. Zig's linker (`cargo zigbuild`) leaves the functions that
# never run out of a Linux profile, as macOS does, and more of them: a profile that matches gave
# 1,214 warnings for Linux ARM64, which is over the limit.
echo "Building binary with profile data"
build "-Cprofile-use=$PGO_DATA/merged.profdata" "-Cllvm-args=-pgo-warn-missing-function" \
    2>&1 | tee "$PGO_DATA/build.log"
unmatched=$(grep -c -e "no profile data available for function" \
    -e "function control flow change detected" "$PGO_DATA/build.log") || true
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
