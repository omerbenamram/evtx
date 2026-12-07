#!/usr/bin/env bash
# Builds a test fixture for carving EVTX chunks out of NTFS-compressed data.
#
# It formats a small NTFS volume with the given cluster size, copies the log into a folder
# marked compressed (so NTFS stores it as LZNT1 compression units), and writes the part of the
# volume that holds the log's compressed clusters to the output file. The output starts
# `lead` bytes (a multiple of 512, default 0) before the first cluster of the log, so the
# clusters of the output are not aligned to its offset 0 when `lead` is not a multiple of the
# cluster size, as on a disk image whose partition does not start on a cluster boundary.
#
# Needs root, FUSE, `mkntfs`, `ntfs-3g`, `ntfsinfo` (ntfs-3g package) and python3.
#
# Usage: scripts/make_ntfs_compressed_fixture.sh <log.evtx> <cluster size> <output> [lead]
set -euo pipefail

if [[ $# -lt 3 ]]; then
    echo "usage: $0 <log.evtx> <cluster size: 512|1024|2048|4096> <output> [lead bytes]" >&2
    exit 2
fi
log=$(realpath "$1")
cluster=$2
output=$3
lead=${4:-0}

work=$(mktemp -d)
cleanup() {
    mountpoint -q "$work/mnt" && umount "$work/mnt"
    rm -rf "$work"
}
trap cleanup EXIT

volume="$work/volume.img"
# Room for the log three times over, so that NTFS has no reason to fragment it.
log_mib=$(( $(stat -c %s "$log") >> 20 ))
truncate -s $(( log_mib * 3 + 32 ))M "$volume"
mkntfs --force --quiet --fast --cluster-size "$cluster" "$volume" >/dev/null 2>&1
mkdir "$work/mnt"
ntfs-3g -o compression "$volume" "$work/mnt"
mkdir "$work/mnt/logs"
# FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_COMPRESSED: files created in it are compressed.
python3 -c "import os, sys; os.setxattr(sys.argv[1], 'system.ntfs_attrib_be', (0x810).to_bytes(4, 'big'))" "$work/mnt/logs"
cp "$log" "$work/mnt/logs/log.evtx"
sync
used_kib=$(du -k "$work/mnt/logs/log.evtx" | cut -f1)
size_kib=$(( $(stat -c %s "$log") / 1024 ))
umount "$work/mnt"
echo "the log takes ${used_kib} KiB of ${size_kib} KiB on the volume" >&2
if (( used_kib * 2 > size_kib )); then
    echo "the log was not compressed" >&2
    exit 1
fi

# The clusters of the log's \$DATA attribute: from the first to the last one used.
ntfsinfo -F /logs/log.evtx -v "$volume" 2>/dev/null >"$work/info.txt"
python3 - "$volume" "$work/info.txt" "$cluster" "$output" "$lead" <<'EOF'
import re
import sys

volume, info, cluster, output, lead = sys.argv[1], sys.argv[2], int(sys.argv[3]), sys.argv[4], int(sys.argv[5])
runs = []
in_data = False
for line in open(info):
    if line.startswith("Dumping attribute"):
        in_data = "$DATA" in line
    match = re.match(r"\s+0x([0-9a-f]+)\s+0x([0-9a-f]+)\s+0x([0-9a-f]+)\s*$", line)
    if in_data and match:
        runs.append((int(match.group(2), 16), int(match.group(3), 16)))
runs.sort()
for (lcn, length), (next_lcn, _) in zip(runs, runs[1:]):
    if lcn + length != next_lcn:
        sys.exit(f"the log's clusters are not contiguous: a run ends at {lcn + length}, the next starts at {next_lcn}")
start = runs[0][0] * cluster - lead
end = (runs[-1][0] + runs[-1][1]) * cluster
with open(volume, "rb") as f:
    f.seek(start)
    data = f.read(end - start)
open(output, "wb").write(data)
print(f"wrote {len(data)} bytes from volume offset {start}", file=sys.stderr)
EOF
