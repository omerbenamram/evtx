#!/usr/bin/env python3
"""Seeds each fuzz target's corpus, fuzz/corpus/<target>/, from samples/.

- evtx_file: each log, cut to its file header and first two chunks.
- evtx_chunk: the first chunks of each log, those that have the chunk magic.
- wevt_pe: the PE files in samples/dlls, which git-lfs keeps.
- wevt_template: the WEVT_TEMPLATE (CRIM) blobs in those PE files.
- mta: the .MTA files.
- carve: the NTFS-compressed logs in samples/ntfs_compressed, the first chunk of a log
  without its file header, chunks split in two with a gap between the pieces, raw and
  compressed, for the search that puts them together, and a chunk without its first 4 KiB
  (its records are lone records) followed by the template manifest of services.exe.
"""

import hashlib
import pathlib
import struct

FILE_HEADER = 4096
CHUNK = 65536
CHUNKS_PER_LOG = 8

root = pathlib.Path(__file__).resolve().parent.parent
samples = root / "samples"
corpus = root / "fuzz" / "corpus"
seeds = {}


def seed(target, data):
    folder = corpus / target
    folder.mkdir(parents=True, exist_ok=True)
    (folder / hashlib.sha1(data).hexdigest()).write_bytes(data)
    seeds[target] = seeds.get(target, 0) + 1


for log in sorted(samples.rglob("*.evtx")):
    data = log.read_bytes()
    if not data.startswith(b"ElfFile\0"):
        continue
    seed("evtx_file", data[: FILE_HEADER + 2 * CHUNK])
    ends = range(FILE_HEADER + CHUNK, len(data) + 1, CHUNK)
    chunks = [data[end - CHUNK : end] for end in ends]
    chunks = [chunk for chunk in chunks if chunk.startswith(b"ElfChnk\0")]
    for chunk in chunks[:CHUNKS_PER_LOG]:
        seed("evtx_chunk", chunk)



def crim_blobs(data):
    """Each CRIM blob in data whose size, as its header says, fits in data."""
    start = data.find(b"CRIM")
    while start != -1:
        if start + 8 <= len(data):
            (size,) = struct.unpack_from("<I", data, start + 4)
            if 16 <= size <= len(data) - start:
                yield data[start : start + size]
        start = data.find(b"CRIM", start + 1)


for pe in sorted((samples / "dlls").iterdir()):
    data = pe.read_bytes()
    seed("wevt_pe", data)
    for blob in crim_blobs(data):
        seed("wevt_template", blob)

for mta in sorted(samples.rglob("*.MTA")):
    seed("mta", mta.read_bytes())

for image in sorted((samples / "ntfs_compressed").glob("*.bin")):
    seed("carve", image.read_bytes())
seed("carve", (samples / "security.evtx").read_bytes()[FILE_HEADER : FILE_HEADER + CHUNK])
log = (samples / "security.evtx").read_bytes()
headless = log[FILE_HEADER + CHUNK + 4096 : FILE_HEADER + 2 * CHUNK]
for blob in crim_blobs((samples / "dlls" / "services.exe").read_bytes()):
    seed("carve", headless + blob)

# A chunk is put together from pieces when its file is fragmented: one split 20 KiB into its
# records with a sector of zeros in between, followed by the next chunk, and a compressed one
# split inside a compression unit, at a 512-byte cluster.
security = (samples / "security.evtx").read_bytes()[FILE_HEADER : FILE_HEADER + 2 * CHUNK]
seed("carve", security[:20480] + bytes(512) + security[20480:])
compressed = (samples / "ntfs_compressed" / "post-Security_c512.bin").read_bytes()
seed("carve", compressed[:11264] + bytes(1024) + compressed[11264:])

# A chunk whose first and last record IDs are the largest a record can have, and whose first
# record has that ID: the walk over its records must stop there, not count past it.
largest = bytearray(security[:CHUNK])
largest[24:40] = (2**64 - 1).to_bytes(8, "little") * 2
largest[512 + 8 : 512 + 16] = (2**64 - 1).to_bytes(8, "little")
seed("carve", bytes(largest))

for target, count in sorted(seeds.items()):
    print(f"{target}: {count} seeds")
