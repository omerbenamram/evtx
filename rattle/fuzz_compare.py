"""Damages sample logs at random, and compares what a port and evtx_dump write for them.

Usage: fuzz_compare.py PORT EVTX_DUMP SAMPLES ROUNDS [SEED]

It prints each input that they differ on, which it keeps in the folder `differ`.
"""

import pathlib
import random
import subprocess
import sys
import tempfile

CHUNK = 0x10000
# Bytes that mean something somewhere in a chunk: tokens, types and sizes.
TELLING = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0x21, 0x41, 0x45, 0x46, 0x81, 0xFF]


def damage(log: bytes, rng: random.Random) -> bytes:
    """One or two chunks of `log` with some bytes changed."""
    chunks = (len(log) - 4096) // CHUNK
    first = rng.randrange(chunks)
    count = min(rng.choice([1, 1, 2]), chunks - first)
    body = bytearray(log[4096 + first * CHUNK : 4096 + (first + count) * CHUNK])
    used = min(len(body), int.from_bytes(body[48:52], "little") or len(body))
    for _ in range(rng.choice([1, 1, 2, 3, 5, 10, 30])):
        at = rng.randrange(used)
        kind = rng.random()
        if kind < 0.4:
            body[at] = rng.choice(TELLING)
        elif kind < 0.6:
            body[at] = rng.randrange(256)
        elif kind < 0.8:
            body[at] ^= 1 << rng.randrange(8)
        else:
            source, size = rng.randrange(used), rng.choice([2, 4, 8, 16, 64])
            body[at : at + size] = body[source : source + size].ljust(size, b"\0")
    if rng.random() < 0.05:
        del body[rng.randrange(len(body)) :]
    return log[:4096] + bytes(body[: count * CHUNK])


def run(command: list[str]) -> tuple[int, bytes]:
    done = subprocess.run(command, capture_output=True, timeout=60)
    return done.returncode, done.stdout


def main() -> None:
    port, rust, samples, rounds = sys.argv[1:5]
    rng = random.Random(int(sys.argv[5]) if len(sys.argv) > 5 else 0)
    paths = sorted(pathlib.Path(samples).rglob("*.evtx"))
    logs = [data for data in (path.read_bytes() for path in paths) if len(data) >= 4096 + CHUNK]
    different = 0
    with tempfile.TemporaryDirectory() as folder:
        path = pathlib.Path(folder, "damaged.evtx")
        for number in range(int(rounds)):
            path.write_bytes(damage(rng.choice(logs), rng))
            for form in ("xml", "jsonl"):
                want = run([rust, "-t", "1", "-o", form, str(path)])
                got = run([port, str(path), "-o", form, "-t", str(rng.choice([1, 4]))])
                if want != got:
                    different += 1
                    pathlib.Path("differ").mkdir(exist_ok=True)
                    kept = pathlib.Path("differ", f"{number}.{form}.evtx")
                    kept.write_bytes(path.read_bytes())
                    print(f"different: {kept} (exit {want[0]} and {got[0]})", flush=True)
    print(f"{rounds} inputs, {different} differences")


main()
