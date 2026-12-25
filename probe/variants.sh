#!/bin/bash
# One instrumented build, then two builds for each set of profile runs. Temporary.
set -e -o pipefail
HOST=$(rustc -vV | sed -n 's/host: //p'); TARGET=${TARGET:-$HOST}
D=/tmp/pv; rm -rf $D; mkdir -p $D
if command -v cygpath >/dev/null; then D=$(cygpath -m "$D"); fi
PROFDATA="$(rustc --print sysroot)/lib/rustlib/$HOST/bin/llvm-profdata"
EXT=""; case "$TARGET" in *windows*) EXT=.exe ;; esac
OUT=target/$TARGET/release/evtx_dump$EXT
b() { RUSTFLAGS="$1" cargo build -q --release --bin evtx_dump --target "$TARGET"; }
mkdir -p bin
b ""; cp $OUT bin/plain$EXT
b "-Cprofile-generate=$D/raw"; cp $OUT $D/gen$EXT
prof() { # prof <dir> <args>...
  local d=$1; shift
  find samples -name '*.evtx' -print0 | while IFS= read -r -d '' f; do
    LLVM_PROFILE_FILE="$D/$d/%m_%p.profraw" $D/gen$EXT "$@" "$f" >/dev/null 2>&1 || true
  done
}
for k in 1 2; do
  prof json$k -t 1 -o json; prof xml$k -t 1 -o xml; prof t8$k -t 8 -o json
  prof sep$k -t 1 -o json --separate-json-attributes
  "$PROFDATA" merge -o $D/base$k.profdata $D/json$k $D/xml$k $D/t8$k
  "$PROFDATA" merge -o $D/thr$k.profdata $D/json$k $D/xml$k $D/t8$k $D/sep$k
  "$PROFDATA" merge -o $D/det$k.profdata $D/json$k $D/xml$k $D/sep$k
done
for v in base1 base2 thr1 thr2 det1 det2; do
  b "-Cprofile-use=$D/$v.profdata"; cp $OUT bin/$v$EXT
done
ls -l bin
