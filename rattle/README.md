# The EVTX parser in Rattle

This is a port of the `evtx_dump FILE` command to [Rattle](https://github.com/anthropics/rattle), Anthropic's Rust-like language with proofs. It is an experiment, made to compare Rattle with Rust and with [Blood](https://github.com/anomalyco/blood), which the parser was also ported to. The Rust crate is the parser to use. [`rattle-total/`](../rattle-total) is a second version, written around the features that only Rattle has.

The port prints the same bytes as the Rust `evtx_dump`, is faster in every test, and has a proof that no input can make it corrupt memory. Most of the speed isn't the language: rustc builds the same source, and on one core and a large log that build takes the same time.

## Results

Measured on 2026-12-23 on a cloud machine with 4 cores of a 2.3 GHz Xeon, with Rattle at commit `3237c14`, Blood 0.0.19 and rustc 1.100.1. All programs ran on this machine. Times are medians of 60 runs, with the programs taking turns, and the output goes to `/dev/null`.

The logs are from `samples/`: `security_big_sample.evtx` (31.5 MB, 62,031 records), `Application.evtx` (4.2 MB) and `E_Windows_system32_winevt_logs_Microsoft-Windows-CAPI2%4Operational.evtx` (1 MB).

### Time

| Log, format | Cores | Rust `evtx_dump` | Blood | Blood with a profile | This source, rustc | This source, Rattle |
| --- | --- | --- | --- | --- | --- | --- |
| 31.5 MB, XML | 1 | 37.9 ms | 35.0 ms (-8%) | 32.5 ms (-14%) | 31.1 ms (-18%) | 31.0 ms (-18%) |
| 31.5 MB, JSONL | 1 | 39.4 ms | 36.4 ms (-8%) | 33.5 ms (-15%) | 31.7 ms (-20%) | 31.7 ms (-20%) |
| 31.5 MB, XML | 4 | 23.4 ms | 18.2 ms (-22%) | 17.2 ms (-26%) | 16.5 ms (-30%) | 14.0 ms (-40%) |
| 31.5 MB, JSONL | 4 | 22.8 ms | 18.7 ms (-18%) | 17.3 ms (-24%) | 16.4 ms (-28%) | 13.4 ms (-41%) |
| 4.2 MB, XML | 1 | 10.2 ms | 9.1 ms (-11%) | 8.8 ms (-14%) | 8.8 ms (-14%) | 7.6 ms (-25%) |
| 4.2 MB, JSONL | 1 | 11.0 ms | 9.9 ms (-10%) | 9.3 ms (-15%) | 9.6 ms (-13%) | 8.3 ms (-25%) |
| 4.2 MB, XML | 4 | 8.1 ms | 6.9 ms (-15%) | 6.8 ms (-17%) | 7.7 ms (-6%) | 6.2 ms (-24%) |
| 4.2 MB, JSONL | 4 | 8.0 ms | 6.7 ms (-17%) | 6.5 ms (-19%) | 7.2 ms (-10%) | 5.8 ms (-27%) |
| 1 MB, XML | 1 | 4.7 ms | 3.1 ms (-35%) | 2.8 ms (-40%) | 3.2 ms (-32%) | 2.3 ms (-50%) |
| 1 MB, JSONL | 1 | 5.4 ms | 3.9 ms (-28%) | 3.4 ms (-38%) | 4.0 ms (-25%) | 2.9 ms (-47%) |
| 1 MB, XML | 4 | 5.2 ms | 3.5 ms (-33%) | 3.3 ms (-36%) | 5.1 ms (-2%) | 3.8 ms (-26%) |
| 1 MB, JSONL | 4 | 5.2 ms | 3.5 ms (-33%) | 3.3 ms (-36%) | 5.2 ms (0%) | 4.1 ms (-21%) |

- "Rust `evtx_dump`" is `cargo build --release --features fast-alloc`. "Blood" is `blood build evtx.main --lto full`. "Rattle" is the proved build at `-O3`.
- A second run of the whole table agreed with this one to within 6 points.
- Rattle has no tool for making a profile of your own program, so there is no such column for it.

### Where the differences come from

- **The design gives the lead on one core.** rustc and Rattle build the same source, and on the 31.5 MB log the two programs take the same time. Rattle's runs about 9% more instructions than rustc's (395 million against 360 million for XML), and 5% fewer than `evtx_dump` (422 million).
- **The start of the program gives much of the lead on small logs.** On a log without records, the Rattle program takes 0.4 ms, the rustc build of the same source 1.3 ms, Blood's 1.3 ms and `evtx_dump` 1.8 ms. The Rattle program is static, and its runtime does little.
- **On four cores the Rattle program is ahead of the rustc build of the same source too,** by about 2.5 to 3 ms on the large log. Why wasn't measured. The start is about 1 ms of it.
- **On the 1 MB log, one thread is faster than four** for the port. Blood's is the fastest on four cores there.
- **The choice of processor and the overflow checks make little difference.** Rattle builds for x86-64-v3 and checks integer overflow. A static rustc build with both takes the same time as the plain one, to within 2% on one core and the large log.

### Size, memory and build time

| | Rust `evtx_dump` | Rust, only the port's features | Blood | This source, rustc | This source, Rattle |
| --- | --- | --- | --- | --- | --- |
| Program, stripped | 4,223,376 bytes | 1,296,056 bytes | 657,024 bytes | 543,624 bytes | 528,952 bytes |
| Peak memory, 1 core, 31.5 MB log | 6.0 MiB | 3.4 MiB | 2.7 MiB | 2.7 MiB | 1.1 MiB |
| Peak memory, 4 cores, 31.5 MB log | 11.1 MiB | 6.3 MiB | 6.5 MiB | 4.6 MiB | 3.0 MiB |
| Build from nothing | 77 s | 35 s | 9 s | 6 s | about 1 s, or 31 s with the proof |

- `evtx_dump` also carves, rebuilds logs, reads message tables and more. Compare the size of the port with the second column, which is `rust-minimal` of the Blood port.
- The rustc build of the port needs glibc, and the Rattle program needs nothing.
- The standard libraries come compiled, except that Rattle proves its own once: the first build with proofs took 10 minutes, with the port.
- **Rattle's compiler has no release.** To build it from source took 5 hours on 4 cores.

## What is proved

The build gives a verdict on the executable, which the proof checker AnTT checks. It says that every run, on any file and with any order of the threads, has no undefined behavior: no read or write out of bounds, no use of freed memory, no data race. This covers the standard library and the machine code that the optimizer wrote. The port has no `unsafe` and no code from outside Rattle, and no axioms were needed.

It doesn't say that:

- **the output is right.** The comparisons below are what shows that.
- **the program never stops early.** A bad index or an overflow stops it, as does running out of stack or memory. It doesn't promise to end either. No damaged log that was tried did any of this.
- **it is fast or small.** Proofs don't cover time or memory.

The verdict rests on parts that nobody has proved, which [Rattle's threat model](https://github.com/anthropics/rattle/blob/main/rattle/docs/THREAT_MODEL.md) lists: the checker, the front end that reads the source, the contracts of the standard library, the model of x86 and Linux, and the `rattle` program itself. It expects bugs there.

A Rattle program can prove more, such as that it never panics. That needs contracts, which `.rs` files can't have. This port has none.

Neither the Rust parser nor the Blood port has a proof. The Rust crate forbids `unsafe` in its own code, but `utf16-simd` and other crates that it uses have some.

## What was tested

The proved program gives the same output and exit status as `evtx_dump` on all 37 logs in `samples/`, in both formats, on one thread and on four, and on 1,000 logs that were damaged at random.

## What it covers

`evtx_dump FILE [-o xml|jsonl] [-t THREADS]` with the default settings: the file, chunk and record headers, BinXML with templates, every type of value and arrays of them, and nested fragments. A record that can't be read is left out and reported, and the exit status is then 3.

It leaves out the rest of `evtx_dump`: carving and rebuilding, `--recover-records`, `--separate-json-attributes`, the choice of events, `.MTA` files and message text, and ANSI code pages other than windows-1252. The text of the errors is its own. There is no library, Python or WebAssembly build. The Blood port covers the same.

Rattle builds only for x86-64 Linux, and its programs need a processor with AVX2. `evtx_dump` also runs on macOS, Windows, ARM and older processors.

## How it is made

It has the design of the Rust parser: a template is compiled once into a program that writes its fixed text and puts each record's values in. The source is in `.rs` files, which Rattle reads in its Rust dialect. It uses only what both compilers take, so `cargo build` builds it too. Rattle took it without a change.

These parts differ from the Rust parser:

- The start of a record, which is mostly the same as the last one's, is copied from it where the values are the same.
- The text of a long value that comes back is copied from where it was last written.
- Text and integers are written eight characters at a time, with ordinary integer arithmetic. The Rust parser uses the `utf16-simd` and `itoa` crates.
- Each worker takes a batch of chunks, renders it and writes it when its turn comes. In the Rust parser one thread hands out the chunks and writes the output.

The Rust parser could do all of this too.

## Build and check it

With rustc, `cargo build --release` in this directory.

With Rattle, build its compiler as [its README](https://github.com/anthropics/rattle/tree/main/rattle#building-from-source) says. Then link this directory into its workspace, so that the proofs of the standard library are kept between builds, and build it there:

```sh
cd /path/to/rattle/rattle
ln -s /path/to/evtx/rattle evtx_port
bazel build //evtx_port:evtx_dump_port      # optimized and proved
bazel build //evtx_port:evtx_dump_unproved  # optimized only
```

`compare.sh` and `fuzz_compare.py` compare a build with the Rust program, and `bench.py` times programs in turns:

```sh
cargo build --release --features fast-alloc --manifest-path ../Cargo.toml
./compare.sh PORT ../target/release/evtx_dump
python3 fuzz_compare.py PORT ../target/release/evtx_dump ../samples 1000
python3 bench.py 60 ../samples Rust=../target/release/evtx_dump Rattle=PORT
```

Valgrind can't run a Rattle program, because the program asks Linux at its start how far the stack can grow. `countable.py` makes a copy that doesn't ask, which cachegrind can count.
