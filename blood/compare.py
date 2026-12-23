#!/usr/bin/env python3
"""Check that the Blood port prints the same bytes as the Rust evtx_dump.

usage: compare.py RUST BLOOD [--damaged FILES] [--seed N]

Runs both programs on every log in ../samples, in both formats, and compares what they print and
their exit status. The port runs on one thread and on four. With --damaged, it also makes FILES
logs of 40 chunks each, taken from the samples and damaged at random, and compares on those. It
keeps a log that the programs differ on.
"""

import argparse
import pathlib
import random
import struct
import subprocess
import sys
import tempfile

SAMPLES = pathlib.Path(__file__).resolve().parent.parent / "samples"
FILE_BLOCK = 4096
CHUNK_SIZE = 65536
# The fragment header and the token that nearly every template instance starts with.
INSTANCE = b"\x0f\x01\x01\x00\x0c"
VALUE_TYPES = [*range(0x16), 0x21, *range(0x81, 0x96)]
TOKENS = [*range(0x10), 0x41, 0x45, 0x46, 0x47, 0x48, 0x49]
UNITS = [0, 1, 2, 3, 4, 8, 9, 10, 13, 16, 0x22, 0x26, 0x3C, 0xD800, 0xDC00, 0xFFFE, 0xFFFF]


def same(rust, blood, path):
    """Whether both programs do the same with a log. Prints where they first differ."""
    result = True
    for output in "xml", "jsonl":
        a = subprocess.run([rust, "-t", "1", "-o", output, path], capture_output=True)
        for threads in "1", "4":
            b = subprocess.run([blood, path, "-o", output, "-t", threads], capture_output=True)
            if a.stdout == b.stdout and a.returncode == b.returncode:
                continue
            result = False
            pairs = enumerate(zip(a.stdout, b.stdout))
            at = next((i for i, (x, y) in pairs if x != y), min(len(a.stdout), len(b.stdout)))
            status = f"status {a.returncode} and {b.returncode}"
            print(f"{path}: {output} on {threads} thread(s) differs at byte {at}, {status}")
            print(f"  Rust:  {a.stdout[max(0, at - 60):at + 60]}")
            print(f"  Blood: {b.stdout[max(0, at - 60):at + 60]}")
    return result


def sample_chunks(paths, rng):
    """A file header, and up to six whole chunks of each log."""
    chunks = []
    for path in paths:
        log = path.read_bytes()
        starts = range(FILE_BLOCK, len(log) - CHUNK_SIZE + 1, CHUNK_SIZE)
        whole = [log[at : at + CHUNK_SIZE] for at in starts if log.startswith(b"ElfChnk\0", at)]
        rng.shuffle(whole)
        chunks += whole[:6]
    return log[:FILE_BLOCK], chunks


def damage(chunk, rng):
    """Changes a few bytes of a chunk, most of them near its template instances."""
    chunk = bytearray(chunk)
    end = max(600, min(struct.unpack_from("<I", chunk, 48)[0], CHUNK_SIZE))
    instances = []
    at = chunk.find(INSTANCE)
    while at >= 0:
        instances.append(at)
        at = chunk.find(INSTANCE, at + 1)
    for _ in range(rng.choice([1, 2, 3, 5, 10, 30])):
        if instances and rng.random() < 0.45:
            at = rng.choice(instances) + rng.randrange(rng.choice([60, 400, 2500]))
        else:
            at = rng.randrange(512, end)
        at = min(at, CHUNK_SIZE - 6)
        kind = rng.randrange(8)
        if kind == 0:
            chunk[at] ^= 1 << rng.randrange(8)
        elif kind == 1:
            chunk[at] = rng.choice(VALUE_TYPES)
        elif kind == 2:
            chunk[at] = rng.choice(TOKENS)
        elif kind == 3:
            chunk[at] = rng.randrange(256)
        elif kind == 4:
            struct.pack_into("<H", chunk, at, rng.choice([*UNITS, rng.randrange(65536)]))
        elif kind == 5:
            size = min(rng.choice([1, 2, 4, 8, 16, 40]), CHUNK_SIZE - at)
            source = rng.randrange(512, end)
            size = min(size, CHUNK_SIZE - source)
            chunk[at : at + size] = chunk[source : source + size]
        elif kind == 6:
            chunk[at], chunk[at + 1] = chunk[at + 1], chunk[at]
        else:
            # The type in what looks like a value's descriptor: its size, its type and a zero.
            for i in range(at, min(at + 200, CHUNK_SIZE - 4)):
                small = chunk[i] < 64 and chunk[i + 1] == 0 and chunk[i + 3] == 0
                if small and chunk[i + 2] in VALUE_TYPES:
                    chunk[i + 2] = rng.choice(VALUE_TYPES)
                    break
    if rng.random() < 0.05:
        value = rng.choice([0, 512, CHUNK_SIZE, 70000, rng.randrange(CHUNK_SIZE)])
        struct.pack_into("<I", chunk, rng.choice([24, 32, 44, 48]), value)
    return bytes(chunk)


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("rust")
    parser.add_argument("blood")
    parser.add_argument("--damaged", type=int, default=0, metavar="FILES")
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()

    paths = sorted(SAMPLES.rglob("*.evtx"))
    differ = sum(not same(args.rust, args.blood, path) for path in paths)
    print(f"{len(paths)} samples, {differ} differ")

    rng = random.Random(args.seed)
    header, chunks = sample_chunks(paths, rng)
    directory = pathlib.Path(tempfile.mkdtemp(prefix="evtx-damaged-"))
    damaged = 0
    for i in range(args.damaged):
        parts = [damage(rng.choice(chunks), rng) for _ in range(40)]
        if rng.random() < 0.3:
            parts[-1] = parts[-1][: rng.randrange(100, CHUNK_SIZE)]
        path = directory / f"{args.seed}-{i}.evtx"
        path.write_bytes(header + b"".join(parts))
        if same(args.rust, args.blood, path):
            path.unlink()
        else:
            damaged += 1
    if args.damaged:
        print(f"{args.damaged} damaged logs, {damaged} differ")
    if not damaged:
        directory.rmdir()
    sys.exit(1 if differ or damaged else 0)


if __name__ == "__main__":
    main()
