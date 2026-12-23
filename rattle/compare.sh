#!/bin/bash
# Compares what a port writes with what the Rust evtx_dump writes, for every sample log.
# Usage: compare.sh PORT EVTX_DUMP [DIRECTORY...]
set -u
port=$1 rust=$2
shift 2
[ $# -gt 0 ] || set -- "$(dirname "$0")/../samples"
same=0 different=0
while IFS= read -r file; do
    for format in xml jsonl; do
        want=$("$rust" -t 1 -o $format "$file" 2>/dev/null | md5sum; echo "${PIPESTATUS[0]}")
        got=$("$port" "$file" -o $format 2>/dev/null | md5sum; echo "${PIPESTATUS[0]}")
        if [ "$want" = "$got" ]; then
            same=$((same + 1))
        else
            different=$((different + 1))
            echo "different: $format $file (exit ${want##* } and ${got##* })" | tr '\n' ' '
            echo
        fi
    done
done < <(find "$@" -iname '*.evtx' | sort)
echo "$same the same, $different different"
[ $different = 0 ]
