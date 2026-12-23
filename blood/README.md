# The EVTX parser in Blood

This is a port of the `evtx_dump FILE` command to [Blood](https://github.com/anomalyco/blood), made to test the claim that Blood makes software faster. It is an experiment. The Rust crate is the parser to use.

The port prints the same bytes as the Rust `evtx_dump`, and it was as fast or faster in every test. That doesn't show that the language is faster. On one core and a large log, a Rust program with the same features takes the same time to within about 3%. The port's larger leads are on four cores and on small logs, where its code is also organised differently.

## Results

Measured on 2026-12-23 with Blood 0.0.19 and rustc 1.100.1, on a cloud machine with 4 cores of a 2.8 GHz Xeon. Times are medians of 60 to 100 runs, with the programs taking turns, and the output goes to `/dev/null`.

The logs are from `samples/`: `security_big_sample.evtx` (31.5 MB, 62,031 records), `Application.evtx` (4.2 MB) and `E_Windows_system32_winevt_logs_Microsoft-Windows-CAPI2%4Operational.evtx` (1 MB).

### Time

| Log, format | Cores | Rust | Blood | Blood with a profile |
| --- | --- | --- | --- | --- |
| 31.5 MB, XML | 1 | 48.6 ms | 46.2 ms (-5%) | 43.1 ms (-11%) |
| 31.5 MB, JSONL | 1 | 49.8 ms | 48.6 ms (-2%) | 43.2 ms (-13%) |
| 31.5 MB, XML | 4 | 26.4 ms | 18.1 ms (-31%) | 17.6 ms (-33%) |
| 31.5 MB, JSONL | 4 | 26.2 ms | 20.3 ms (-23%) | 18.0 ms (-32%) |
| 4.2 MB, XML | 1 | 12.4 ms | 11.2 ms (-10%) | 10.8 ms (-13%) |
| 4.2 MB, JSONL | 1 | 13.6 ms | 12.2 ms (-11%) | 11.4 ms (-16%) |
| 4.2 MB, XML | 4 | 9.6 ms | 7.8 ms (-19%) | 7.8 ms (-19%) |
| 4.2 MB, JSONL | 4 | 10.0 ms | 8.6 ms (-13%) | 8.2 ms (-17%) |
| 1 MB, XML | 1 | 5.5 ms | 3.9 ms (-29%) | 3.5 ms (-36%) |
| 1 MB, JSONL | 1 | 6.6 ms | 5.1 ms (-24%) | 4.2 ms (-36%) |
| 1 MB, XML | 4 | 6.0 ms | 4.3 ms (-29%) | 4.1 ms (-32%) |
| 1 MB, JSONL | 4 | 6.4 ms | 4.7 ms (-27%) | 4.4 ms (-32%) |

- "Rust" is `cargo build --release --features fast-alloc`. "Blood" is `blood build evtx.main --lto full`. The profile is from the other logs in `samples/`, not from these three.
- About 0.6 ms of the difference on every log is the start of the program: `evtx_dump` takes 2.2 ms on a log without records and the port 1.6 ms.
- The machine is a shared one. On four cores, the same comparison moved by up to 8 points between runs.

### Where the differences come from

The same 31.5 MB log, with other builds of both programs:

| Build | 1 core, XML | 1 core, JSONL | 4 cores, XML | 4 cores, JSONL |
| --- | --- | --- | --- | --- |
| Rust `evtx_dump` | 48.6 ms | 49.8 ms | 26.4 ms | 26.2 ms |
| Rust with a profile (`build_pgo.sh`, as the releases) | 51.2 ms | 50.3 ms | 26.2 ms | 26.2 ms |
| Rust with Blood's defaults (x86-64-v3, overflow checks) | 50.4 ms | 51.3 ms | | |
| Rust with only the port's features (`rust-minimal`) | 46.9 ms | 47.1 ms | 24.3 ms | 24.2 ms |
| Blood | 46.2 ms | 48.6 ms | 18.1 ms | 20.3 ms |
| Blood for any x86-64 CPU (`BLOOD_CPU=generic`) | 48.4 ms | 50.9 ms | 18.8 ms | 19.9 ms |
| Blood with a profile | 43.1 ms | 43.2 ms | 17.6 ms | 18.0 ms |

- **On one core the large log is level.** Both languages compile through LLVM. The port runs more instructions than `evtx_dump` (446 million against 422 million for XML, 468 against 421 for JSONL) and takes about the same time.
- **On four cores the threads are organised differently.** In Rust one thread hands out the chunks and writes the output, and the others read and parse. Here each worker takes a chunk, renders it and writes it when its turn comes, and the buffers that were used last are used first. That is probably most of the lead, and Rust could do it too. Nobody has tried it in Rust, so this is a guess.
- **On the small logs the port leads on one core too.** It takes 10 to 11% less time than `rust-minimal` on the 4.2 MB log and 16 to 22% less on the 1 MB log. Much of the work there is to read and compile templates. How much of the lead is the language, and how much is the way that this part was written, wasn't measured.
- **A profile helps the port by 7 to 11%.** It doesn't make the Rust build faster on these logs.

### Size, memory and build time

| | Rust `evtx_dump` | Rust, only the port's features | Blood | Blood, `--opt s` |
| --- | --- | --- | --- | --- |
| Program, stripped | 4,222,896 bytes | 1,296,064 bytes | 656,392 bytes | 525,344 bytes |
| Peak memory, 1 core, 31.5 MB log | 5.8 MiB | 3.4 MiB | 2.8 MiB | |
| Peak memory, 4 cores, 31.5 MB log | 11.0 MiB | 6.5 MiB | 6.5 MiB | |
| Build from nothing | 96 s | 34 s | 10 to 12 s | |

- `evtx_dump` also carves, rebuilds logs, reads message tables and more. Compare the size of the port with the second column.
- The threads cost the port about 290 KB, for the scheduler in Blood's standard library. Before them it was 367,320 bytes.
- The Rust build times include the crates that it depends on. Blood's standard library comes compiled.
- Without `--lto full` the port builds in about a second, and takes 3 to 5% longer on one core.

## What it covers

`evtx_dump FILE [-o xml|jsonl] [-t THREADS]` with the default settings: the file, chunk and record headers, BinXML with templates, every type of value and arrays of them, and nested fragments. A record that can't be read is left out and reported, and the exit status is then 3.

It leaves out the rest of `evtx_dump`: carving and rebuilding, `--recover-records`, `--separate-json-attributes`, the choice of events, `.MTA` files and message text, and ANSI code pages other than windows-1252. The text of the errors is its own. There is no library, Python or WebAssembly build.

## How it is made

It has the design of the Rust parser: a template is compiled once into a program that writes its fixed text and puts each record's values in. These parts differ:

- A chunk is read into a buffer with 64 zero bytes after it, so that a read of a whole register near the end stays inside.
- Integers are formatted eight digits at a time, instead of with the `itoa` crate.
- Blood checks integer overflow by default. The functions that run for every value turn that off with `@overflow(wrap)`.
- Each worker thread grows its heap once at the start (see `grow_heap` in `pipeline.blood`).

The port was tuned by hand, as the Rust parser was before it.

## Build and check it

Install Blood as [its README](https://github.com/anomalyco/blood#readme) says. Then, in this directory:

```sh
blood build evtx.main --lto full -o evtx_dump
blood test
```

`compare.py` runs the port and the Rust program on every log in `samples/`, in both formats, on one thread and on four, and compares the output and the exit status. `--damaged` does the same with logs that it damages at random.

```sh
cargo build --release --features fast-alloc --manifest-path ../Cargo.toml
./compare.py ../target/release/evtx_dump ./evtx_dump --damaged 25
```

`rust-minimal` is the Rust program with only the features of the port.

To build with a profile, `llvm-profdata` has to be the one of the LLVM that Blood links with, which was 18 here:

```sh
blood build evtx.main --lto full --pgo generate -o instrumented
LLVM_PROFILE_FILE=profile.profraw ./instrumented ../samples/system.evtx > /dev/null
llvm-profdata-18 merge -o merged.profdata profile.profraw
blood build evtx.main --lto full --pgo use=merged.profdata -o evtx_dump
```
