"""Times programs that take `FILE -o xml|jsonl -t THREADS`, which take turns so that a busy machine slows all alike.

Usage: bench.py ROUNDS SAMPLES NAME=PROGRAM...
"""

import os
import pathlib
import statistics
import sys
import time

LOGS = {
    "Security, 31.5 MB": "security_big_sample.evtx",
    "Application, 4.2 MB": "Application.evtx",
    "CAPI2, 1 MB": "E_Windows_system32_winevt_logs_Microsoft-Windows-CAPI2%4Operational.evtx",
}


def run(program: str, arguments: list[str], null: int) -> float:
    """Gives the seconds that a run takes."""
    start = time.perf_counter()
    actions = [(os.POSIX_SPAWN_DUP2, null, 1)]
    pid = os.posix_spawn(program, [program, *arguments], os.environ, file_actions=actions)
    _, status = os.waitpid(pid, 0)
    seconds = time.perf_counter() - start
    if status != 0:
        sys.exit(f"{program} {' '.join(arguments)} ended with status {status}")
    return seconds


def main() -> None:
    rounds, samples = int(sys.argv[1]), pathlib.Path(sys.argv[2])
    programs = dict(argument.split("=", 1) for argument in sys.argv[3:])
    first = next(iter(programs))
    null = os.open(os.devnull, os.O_WRONLY)
    print("| Log | Format | Threads | " + " | ".join(programs) + " |")
    print("| --- | --- | --- |" + " --- |" * len(programs))
    for log, file in LOGS.items():
        for form in ("xml", "jsonl"):
            for threads in ("1", str(os.cpu_count())):
                arguments = [str(samples / file), "-o", form, "-t", threads]
                times: dict[str, list[float]] = {name: [] for name in programs}
                for number in range(rounds + 2):
                    for name, program in programs.items():
                        seconds = run(program, arguments, null)
                        # The first two only fill the caches.
                        if number >= 2:
                            times[name].append(seconds)
                base = statistics.median(times[first])
                cells = []
                for name in programs:
                    median = statistics.median(times[name])
                    change = "" if name == first else f" ({median / base - 1:+.0%})"
                    cells.append(f"{median * 1000:.1f} ms{change}")
                print(f"| {log} | {form} | {threads} | " + " | ".join(cells) + " |", flush=True)


main()
