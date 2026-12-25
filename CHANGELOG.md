# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `CarvedChunk::data_extents`: the ranges of the source that a carved chunk was read from, without what is between them. `CarvedChunk::extents` has one range for each piece of the chunk's file, and for a chunk that NTFS compressed such a range can include clusters that are not the chunk's: Windows can leave clusters free between two compressed pieces of a file, and other data can be in them. `data_extents` leaves them out, so a program can tell whether a chunk is inside a part of the source, such as the clusters of a file. The last range can still end in another file's data: the compressed piece that holds the chunk's last whole record is decoded to its end, and where the chunk's file is fragmented after that record, or the chunk is cut short, the rest of the piece is not the chunk's.

### Fixed

- `evtx_dump rebuild --overwrite` no longer replaces the log that it reads from standard input. With `--from-log -` or `--from-raw -`, a log in the output directory that had the name of a rebuilt one was replaced, even when it was the input: `evtx_dump rebuild --overwrite --from-log - -o logs < logs/Security_PC1.evtx`. The run now stops, as it does for an input that is given by its path. A program that uses `evtx::rebuild` gets the same from the new `OutputDir::protect_stdin`.
- `--carve` and `evtx_dump rebuild --from-raw` recover more chunks of a compressed log that are in three or more places on the volume. The carve looks for the rest of such a chunk with 64 tries. When the second piece started with a compression unit, the carve found it early, and then spent all its tries on other ways of going on from the first piece before it looked for the third. It now goes on from such a piece first, to the pieces after it that start with a unit too, with up to 16 tries of their own. When that does not lead to the whole chunk, it tries the other ways as before, with the 64 tries. A test volume that Windows wrote with 512-byte clusters came back with 12,126 of its 12,268 records in 0.18.0, and now comes back whole.
- `--carve` finds the lone records in the clusters that Windows left free after the last compressed piece of a chunk that is cut short by the end of the source, or by a part of it that cannot be read. NTFS compresses a file 16 clusters at a time, and in a log that was copied into a compressed folder the clusters that a piece does not fill stay free. Older records can be in them. The carve took the free clusters up to where the chunk is cut for data of the chunk, and did not look for lone records there. `NtfsCompression::compressed_len`, and the count of LZNT1 bytes that `-v` prints for the chunk, counted them too, and no longer do.
- `--carve` finds the lone records right after the place where a compressed chunk is cut, when its file goes on elsewhere on the volume or the rest of it is gone. The carve decodes such a chunk on past the cut, and takes data that is not compressed for a piece that NTFS stored as it is. It kept none of that for the chunk, but it did not look for lone records there either: up to 52 KiB after the cut were left out. It now looks for them after the last piece in which the chunk has a whole record.

## [0.18.0 - 2026-12-25]

`evtx_dump` is faster. On Linux x86-64, against the released binary of 0.17.0, a dump of `security_big_sample.evtx` or `Application.evtx` takes 32 to 41% less time on four threads and 14 to 22% less on one. The output of the 37 sample logs is the same, as XML and as JSONL. The released binaries for Windows, Linux ARM64 and Linux with musl are now built with profile-guided optimization too, as those for Linux x86-64 and macOS were.

`--carve` and `evtx_dump rebuild --from-raw` now also recover compressed logs that Windows wrote on a volume with clusters smaller than 4 KiB. On a test volume with 512-byte clusters, 0.17.0 recovered 565 of 12,268 records, and this version recovers all of them. One of 36 such volumes made for the tests came back without 142 of its 12,268 records, because the search for the rest of a chunk stopped at its limit. `evtx_dump` now says so and exits with status 3, where 0.17.0 exited with 0, so a script can see that status for a source that used to pass.

The parser now reads records that it used to lose: those after a record with a damaged size, those after a record with the same record ID as the last record of its chunk, and a record whose header holds a time past the year 9999. The first two kinds were lost without an error. The time is one field, which anyone who can change the log can set.

The fix for that time breaks the API of the `evtx` crate in two places: three record types have a new public field, `filetime`, and two error variants are gone. `evtx_dump -t N` now dumps a log on at most N threads. `utf16-simd`, a separate crate of this repository, has a breaking change of its own, which matters only to code that depends on `utf16-simd` directly.

### Breaking changes

- `utf16-simd` 0.3.0: the `sonic-writeext` feature is gone, with `write_json_utf16le`, `write_xml_utf16le` and `write_utf16le_raw`, which wrote to a `sonic_rs` writer. Call `append_json_utf16le`, `append_xml_utf16le` or `append_utf16le_raw` instead. They need no feature, append to a `Vec<u8>`, and return nothing, as they cannot fail.
- `EvtxRecordHeader`, `EvtxRecord` and `SerializedEvtxRecord` have a new public field, `filetime`: the time in the record's header as it is stored. Code that builds one of them with a struct literal, or that matches all of its fields, must add it. Its type, `FileTime`, is now also exported from the crate root, and `FileTime::saturating_timestamp()` is new.
- `timestamp` in the same three types is `Timestamp::MAX` when the header's time is later than `Timestamp` can hold, which is 9999-12-30T22:00 UTC. The parser returned an error for such a record. `DeserializationError::InvalidRecordTimestamp`, that error, is gone, and so is `DeserializationError::InvalidDateTimeError`, which nothing returns any more.
- `evtx_dump --carve` and `evtx_dump rebuild` exit with status 3 when the search for the rest of a cut chunk stopped at its limit, and say so on stderr without `-v`: `The search for the rest of 1 cut chunk stopped at its limit: records of that chunk may be missing from the output.` A log on a volume is often in pieces, and the carve looks for the rest of a chunk that is cut short. It tries 64 ways of putting each chunk together, within a budget of bytes for the whole source. When it stopped there, the run exited with 0 unless something else was wrong, and only a warning with `-v` said so: a script could not tell that the source may hold more of the chunk. One of 36 test volumes that Windows wrote came back without 142 of its 12,268 records this way. A script that takes status 3 as a failure now gets it for such a source. `-v` names each of these chunks, and `rebuild-report.json` has their number for each raw source as `searches_stopped`, with `incomplete` true when it is not 0. In the library, `CarvedChunk::search_stopped` and `CarvedEvtx::searches_stopped()` are new, `InputKind::Carve` has the new field `searches_stopped`, `RebuildReport::searches_stopped()` is new, and `InputReport::is_incomplete()` is true for a carve that stopped such a search.

### Changed

- `evtx` no longer depends on `sonic-rs`, and `utf16-simd` has no dependencies at all. `evtx` used that JSON library for one thing, to escape UTF-8 text for JSON. `json-escape-simd` does that now: it is the escaper of `sonic-rs` as a crate of its own. A build compiles 5 fewer crates and spends 7 seconds less in the compiler: `sonic-rs`, `sonic-simd`, `sonic-number`, `faststr`, `bytes`, `ref-cast` and `ref-cast-impl` are gone, and `json-escape-simd` and `escape-simd` are new. The output is the same.
- `utf16-simd`: the `escape_*_into` functions no longer fill the buffer with zeros before they write to it.
- `evtx_dump` uses the system's allocator on every platform, and `tikv-jemallocator` and `rpmalloc` are no longer dependencies. The `fast-alloc` feature built `evtx_dump` with jemalloc, or with rpmalloc on Windows. The released binaries for Linux with glibc, macOS and Windows were built with it. The static binary for Linux with musl never was, and is built as before. The feature now does nothing. Its name stays, so a build that asks for it still works, and that build needs no C compiler for an allocator. The changes under "Performance" below made the system's allocator as fast. On GitHub's runners, against the same code with jemalloc or rpmalloc:
  - Linux with glibc, x86-64 and ARM64: a dump takes 1 to 12% less time. The exception is `security_big_sample.evtx` as XML on one thread on x86-64, which takes up to 1% more.
  - macOS on Intel: up to 16% less time. The exception is `Application.evtx` with `--separate-json-attributes` on one thread, which takes 2 to 3% more. On Apple silicon the runner was too noisy to tell the two apart.
  - Windows: between 8% less time and 2% more. `security_big_sample.evtx` on one thread and `Application.evtx` with `--separate-json-attributes` are the slower ones.

  A build from source with `fast-alloc` for Linux with musl, or for a 32-bit target, also had jemalloc and now has the system's allocator. Nothing was measured there.
- A clean build of `evtx_dump` compiles 10 fewer crates. The PE parser no longer brings its ELF, Mach-O and archive code, and `evtx_dump` writes its log lines itself, without `simplelog`. Log lines from `-v` are the same. The lines that `-vv` adds name the thread as `ThreadId(1)`, where they had `(1)`.
- `evtx_dump -t N` dumps a log on at most N threads, and on no more than there are cores. N used to limit only the chunks queued for a pool with a thread for each core, to 2N, so `-t 2` could keep four cores busy. The default is still a thread for each core. The dump no longer uses that pool, so `RAYON_NUM_THREADS` does not affect it. A log with fewer chunks than that gets one thread for each chunk, so a log of one chunk starts none. With `--carve`, the search of the input still has one thread of its own, as before. `evtx_dump rebuild -t N` and the record iterators of `EvtxParser` work as before.
- `EvtxParser::try_for_each_rendered_chunk` and the same function of `CarvedEvtx` replace `EvtxParser::rendered_chunks`, `chunks_xml_bytes`, `chunks_json_bytes` and `CarvedEvtx::rendered_chunks`. All of these are hidden from the documentation and are not part of the supported API: `evtx_dump` uses them. The new functions call a closure with each rendered chunk, need a reader that is `Send`, and pass over a chunk without a record or an error.

### Performance

- Compiling an event template to an XML program calls the allocator about 5 times, where it took about 24. A JSON program takes about 9, because each JSON object still makes two short lists of names. The names of a chunk's string table share one allocation. On one thread, `evtx_dump -o xml Application.evtx`, a log of 632 templates, allocates 4,800 blocks where it took 15,300, and runs 4.5% fewer instructions with glibc's allocator. The same log runs 4.8% fewer for JSONL, and 2.8% fewer with `--separate-json-attributes`. A log of few templates, such as `security_big_sample.evtx`, runs 0.2% fewer for XML and 1.9% fewer for JSONL. The output is the same.
- A name that several buckets of a damaged string table reach is read once, and `evtx_dump -v` warns once about the damage after it. A crafted table whose names share their bytes is cached up to about 1.5 times the chunk's size, with one warning. The records that use the other names read them from the chunk.
- `evtx_dump` writes to a pipe faster on Linux. It now asks the system for a pipe of 256 KiB instead of 64 KiB, so that a whole rendered chunk fits and the program does not wait for the reader several times for each one. `evtx_dump -o jsonl security_big_sample.evtx | cat` takes 25% less time on one thread and 8% less on four. Where the system refuses, the pipe stays as it is and the output is the same.
- `evtx_dump` dumps a log faster on several threads. The threads that read and render the chunks now write them too, in the order of the chunks, where one more thread used to collect and write what they had rendered. On four cores, with the output to `/dev/null`, `security_big_sample.evtx` takes 26% less time as XML and 34% less as JSONL, and `Application.evtx` 15% less. Into a file the JSONL takes 13% less, and into a pipe 4% to 12% less.
- On Linux with glibc, `evtx_dump` gets more from glibc's allocator on several threads. On four cores, with the output to `/dev/null`, `Application.evtx` takes 13% less time as XML and `security_big_sample.evtx` 8% less. The comparison is with the earlier build without `fast-alloc`, which is what `cargo install evtx` gave. glibc grew each thread's heap a page at a time, and each step held up the other threads. `evtx_dump` now sets three parameters of glibc's allocator, `M_TOP_PAD`, `M_MMAP_THRESHOLD` and `M_TRIM_THRESHOLD`: each thread's heap starts with almost 2 MiB of room, and a buffer under 4 MiB stays in the heap. The three win over the same settings in `GLIBC_TUNABLES`. A dump uses up to 3 MB more memory on the samples: `Application.evtx` with `--separate-json-attributes` went from 10 to 13 MB.
- Rendering a record from its tree asks the system for memory about half as often. The dump does this for some records, mostly with `--separate-json-attributes`, and `EvtxParser::records`, `records_json` and the other record iterators do part of it for every record. With `--separate-json-attributes` on one thread, a dump of `Application.evtx` makes 24,733 allocations where it made 45,915, and runs 1.6% fewer instructions. A log of CAPI2 events makes 54% fewer allocations and runs 1.6% fewer instructions. The output is the same.
- The released `evtx_dump` binaries for Linux x86-64 and macOS are faster. They are built twice: the first build runs the sample logs and records a profile, and the second build is optimized with it. From 0.9.0 to 0.17.0, `build_pgo.sh` made the first build without `fast-alloc` and the second with it. The profile then matched no function of `evtx`, and the binary ran 4% more instructions for `security_big_sample.evtx` as XML than one built without a profile. Both builds now get the same features, and the script reports a profile that does not match. On Linux x86-64 on one thread, against a binary from the script as it was, `security_big_sample.evtx` runs 14.5% fewer instructions as XML and 6.6% fewer as JSONL, and takes 8 to 13% less time. `Application.evtx` runs 16.5% fewer as XML. On macOS on Apple silicon, `security_big_sample.evtx` takes 15 to 18% less time on one thread.
- The released `evtx_dump` binaries for Windows, Linux ARM64 and Linux with musl are now built with a profile too. On GitHub's runners, against a build without one, 15 dumps of four sample logs take 4 to 14% less time on Windows, 4 to 25% less on Linux ARM64 and 2 to 18% less with musl. The output is the same. The ARM64 binary is now linked on an old Linux in a container, where it was linked with Zig. It runs with glibc 2.17 or newer, where it needed 2.18, and it needs `libgcc_s.so.1`, as the x86-64 binary does.
- The released `evtx_dump` binaries dump faster with `--separate-json-attributes`. The flag has code of its own for the attributes, and with it more records are rendered from their tree: half of the records of `Application.evtx`, where it is 3% without the flag. The run that records the profile never used the flag, so the compiler built that code for size. The run now also dumps each sample with the flag. On GitHub's runners, `Application.evtx` and a log of CAPI2 events take 2 to 5% less time with the flag, on Linux x86-64, Linux ARM64, Linux with musl and Windows. The other dumps take the same time. Counted in instructions on Linux x86-64, `security_big_sample.evtx` runs 0.5% more as XML and 0.4% fewer as JSONL.
- Two release builds of the same code are now equally fast. The run that records the profile also dumps each sample on 8 threads, and the threads lost counts by chance. So each build got a slightly different profile: one build ran 1.7% more instructions than another for `security_big_sample.evtx` as XML. The counters are now atomic, and two builds from separate profiles were within 0.03% of each other on ten dumps.
- Numbers, dates and short strings are written faster in a build without a profile. There a dump of `security_big_sample.evtx` on one thread takes 6% less time as XML and 3% less as JSON. That is the build of `cargo install evtx` and of a program that uses the library. The released binaries are built with a profile: the one for Linux x86-64 takes the same time as before, and the others were not measured.
- In a build without a profile, `evtx_dump -o xml` takes another 3% less time on one thread for the same log. The renderer no longer makes a function call for each element to decide what to do with its value. The released binary for Linux x86-64, which is built with a profile, takes the same time as before.
- An ANSI string that ends in a NUL is read without a copy. Each of the 501 ANSI strings in the sample logs ends in one, and the copy went byte by byte. The LiveId log of the samples, which is mostly such strings, runs 35% fewer instructions as XML and 58% fewer as JSONL. Logs without them are as fast as before, and the output is the same.

### Fixed

- A record whose header holds a time past the year 9999 is read like any other. That time is one field, and anyone who can change the log can overwrite it. The parser returned an error for the record and lost its content, and `evtx_dump` exited with status 3. When the record before it was damaged too, or when it was a stale record, it was lost without an error, and `evtx_dump rebuild` left it out of the new log. The new field `filetime` has the time as it is stored. The test suite of the Hayabusa project found this bug.
- A live record whose size is damaged no longer hides the records after it. When the size was too large, the parser went on after the bytes that it claims. If those took in whole records, they were lost without an error, also with `--recover-records`. The parser now checks the copy of the size at the end of each record. When the two differ and a whole record starts inside the first one, the first one ends there and the parser goes on with the next. The Hayabusa project found this bug and the next one, and fixed them first in its fork `hayabusa-evtx`.
- `--recover-records` recovers a stale record that starts inside the end of a live one. A chunk that Windows was writing when it was copied, such as one in a volume shadow copy, can hold one. The parser no longer takes the stale record's first bytes for the end of the live record.
- A chunk is read to its last record when an earlier record has the same record ID as that last one. The parser took the earlier record for the last one and ended the chunk there, without an error. `--recover-records` gave the other records, marked as recovered. The parser now also checks that the chunk header puts its last record there. The Hayabusa project found this bug and fixed it first, in its fork `hayabusa-evtx`.
- `build_pgo.sh` keeps its profile in `target/<target>/pgo-data`, where it used `/tmp/pgo-data`. Two checkouts that ran the script at the same time on one machine shared that folder, and each binary was built from a mix of both profiles, with no warning. The script now stops at once when the path of the checkout has a `%` in it, which LLVM reads as a pattern.
- `--carve` and `evtx_dump rebuild --from-raw` recover logs from compressed NTFS volumes that Windows wrote with clusters smaller than 4 KiB. NTFS compresses 16 clusters at a time. In a log that was copied into a compressed folder, and where a log has grown, Windows leaves the clusters that a compressed piece does not need free. The carve looked for the next piece only right after the one before. It now looks in both places. On volumes that Windows Server 2025 wrote, with 12,268 records in three copied logs and one that the Event Log service wrote itself, 0.17.0 recovered 565 records with 512-byte clusters, 2,128 with 1 KiB, 5,273 with 2 KiB and 12,241 with 4 KiB. The carve now recovers all 12,268 with each. It searches the free clusters between the pieces for other logs, and `NtfsCompression::compressed_len` counts them.
- `--carve` no longer mixes two chunks of a compressed log that is fragmented on the volume. When the end of another chunk of the same log came right after the break, its bytes could complete the record at the break, and the record came out with text from both. The records after it were then those of the other chunk. The carve now looks for the rest of the chunk from the start of the last record before the break. When that record starts in the first compressed piece of the chunk and the chunk's next record does not start after it, its end no longer settles where the pieces after that one are: the carve then looks with every cluster size.
- `--carve` no longer reads the bytes after a cut compressed chunk as the chunk's own because a record of another log lies there. NTFS stores a chunk in several compressed pieces, and the carve reads the second piece from where each cluster size would put it. When the chunk's events CRC32 does not match, it took any record there with an ID in the range of the chunk's header as proof of that cluster size, and the first records of many logs have the same IDs. It then printed the other log's bytes as records of this chunk, some with wrong values, and reported records as lost that the chunk never had. The records after the first piece now count only when the chunk shows that they are its own: one of its records lies across the end of the first piece, or the record with the next ID starts right there, or the chunk's last record is where its header says. Otherwise the chunk keeps the records of its first piece, and the bytes after that piece are searched for lone records. On 288 test volumes that hold one compressed log in two fragments, the carve now prints 9 records that are not in the log, where 0.17.0 printed 29.
- `evtx_dump` and the library no longer panic when the system refuses to start a thread, as it does at a limit on the threads of a user or of a container. A dump goes on with the threads that it has. The scan of `--carve`, of `rebuild --from-raw` and of `CarvedEvtx` searches for lone records without a thread of its own. `evtx_dump rebuild` and the record iterators of `EvtxParser` parse each chunk on the calling thread when Rayon's pool can't start. To find that out they start Rayon's global pool themselves at the first read, which is when Rayon started it by itself.
- `--features fast-alloc` builds for Windows with the GNU toolchain (`x86_64-pc-windows-gnu`). The build failed there with "unresolved import `tikv_jemallocator`".
- A log whose file header gives a wrong size for itself is read like any other. The parser reads the chunks 4096 bytes into the file whatever that size is, but it counted them from the size. With the largest size, 65,535, a log shorter than that could not be opened, with the error "stream size is less than evtx header block size". A longer log lost the error for a damaged last chunk, and `--recover-records` recovered nothing from that chunk. Windows writes 4096 there, so a log with an intact header is read as before. For any other size the parser now logs a warning, which `evtx_dump -v` shows.
- `evtx_dump -f` no longer empties a file that it reads when the path leads through a folder that the run creates. `-f new/../log.evtx log.evtx` names no file until `new` exists, so the check of the output had nothing to refuse, and the run then created `new` and emptied the log, with or without `--overwrite`. Where no file was at the `-f` path when the options were checked, the run now only creates a new file, and fails if something is there by then. A symbolic link to a file that does not exist is refused for the same reason, where the run created that file.
- `evtx_dump -f` can write to a named pipe on Unix. It waited forever, because the check of the output against the files that the run reads opened the pipe. The check now compares device and inode numbers and opens nothing.
- `evtx_dump -f log.evtx - < log.evtx` no longer replaces the log with its own dump. The check of the output did not look at the file on standard input, so with `--overwrite`, or after a yes to the question, the log was lost and the run exited with 0. The run now fails before it reads anything, and leaves the log as it was. `/dev/stdin` as the input works the same way.
- `evtx_dump apply-wevt-cache --output` no longer overwrites a file that the same command names as an input. When the output was the `--evtx` log, the `--cache` file or the `--substitutions-file`, also under another name such as a hard link, the rendered XML replaced it and the run exited with 0. The run now fails at the start and leaves the file as it was.
- `evtx_dump extract-wevt-templates --overwrite` no longer empties a file that it reads. When the `--output` was one of the input files, also under another name such as a link, the command emptied it before it read it. The run now fails and leaves the file as it was.

## [0.17.0 - 2026-12-12]

The new `evtx_dump rebuild` command combines damaged logs and raw bytes
into new EVTX files and reports which record IDs are missing.

```sh
evtx_dump rebuild --from-log Security.evtx --from-raw disk.raw -o logs
```

In the [worked example](https://github.com/omerbenamram/evtx/blob/v0.17.0/website/content/docs/guides/deleted-events.mdx#fill-a-gap-with-a-separately-collected-log),
the intact log fills an 83-record gap. The rebuild drops 2,178 duplicate copies.
For a stream of events, `evtx_dump --carve disk.raw` now also recovers
NTFS-compressed chunks, fragmented chunks and records outside chunks.

Parsing is faster too. On the 62,031-event Security sample with one worker
(`-t 1`), JSON time fell from 70.63 to 46.28 ms, XML from 72.02 to 47.52 ms, and JSON
with `--separate-json-attributes` from 242.74 to 47.49 ms. These are medians
of 36 Hyperfine runs per build on a Linux Ryzen 9 3900X, comparing 0.16.1
with the 0.17 parser at [#428](https://github.com/omerbenamram/evtx/pull/428).
Both builds used profile-guided optimization. All three outputs matched byte for byte.

### Added

- `evtx_dump rebuild --from-log Security.evtx --from-raw disk.raw -o logs` combines
  records from damaged logs and raw data into new EVTX files. Use `--from-log FILE`
  for each EVTX file and `--from-raw SOURCE` for each raw source. You can repeat
  either option, combine them and use `-` once for stdin. Rebuild scans raw data
  for chunks, isolated records and provider templates. Add `--recover-records`
  for slack.
- Rebuild reads chunks at fixed offsets even if the file header gives the wrong
  size. It reports a cut-off chunk header when the full signature survives.
  Losing only the unused space after the records does not count as lost data.
- Rebuild groups records by computer and channel, preserves record IDs and timestamps,
  and separates conflicting runs of IDs into generations (`_gen2`, `_gen3`). Records
  with no reliable log name go to `unknown-log.evtx`. The limit of 4,096 names rises
  with the number of inputs to 16,384. The report counts records grouped under the
  unknown log at this limit.
- Rebuild writes one copy of events with the same log, ID, timestamp and rendered XML.
  It can also identify a lone record missing its templates by matching its original
  bytes to a complete record. The matching chunks must agree on the log, contents
  and templates, including nested definitions. Ambiguous records stay separate.
- `rebuild-report.json` lists completed files, missing IDs, where each log was found,
  duplicates and losses by input. `--json` prints the same report on stdout. The
  command exits with 0 on success, 3 after partial recovery, 1 on failure and 2 for
  invalid arguments. Gaps in IDs alone do not change the exit status.
- Rebuild writes and syncs each file under a temporary name before publishing it.
  Pass `--overwrite` to replace matching outputs. Inputs and their hard links, the
  template cache and unrelated files stay protected. Work from a stable copy.
  If the CRC32 of a whole chunk changes between reads, records that need the
  second read count as lost, even when only slack changed.
- `evtx::rebuild::Rebuild` accepts `EvtxInput` and `CarveInput`. Use `write_to_memory`
  on any target, including WebAssembly. On native targets, `write_to` writes the logs
  and report. Applications that need one combined report can use `write_logs_to`
  with `OutputDir::prepare_report` and `PendingReport::write_json`. Errors include
  the report and identify the files that were completed. Rebuild selects the worker
  count automatically and runs inline when called from a Rayon worker.
- `evtx_dump --carve` and `CarvedEvtx` recover NTFS-compressed chunks and reassemble
  fragments. A join requires a matching events checksum or, for chunks flagged as
  having no checksum, consecutive IDs through the end of the records. Reassembled
  chunks exclude slack. `CarvedEvtx::chunk_origins` and `-v` show the source extents.
  The carver warns when a search reaches its byte or attempt limit.
- The carver also recovers records outside chunks. It looks up their templates
  in surviving bytes, other records, a `--wevt-cache` file and uncompressed provider
  manifests in the source. An `UnknownTemplate` preserves values when names are lost.
  `CarvedEvtx::lone_records`, `lone_record_losses` and `template_manifests` expose
  the results. Rust callers can narrow the scan with `CarveOptions::scan`.
  `Scan::ChunksOnly` skips the lone records needed for most raw fragment joins.
- `--recover-records` and `ParserSettings::recover_records(true)` search full chunks
  with a damaged signature at known positions in an EVTX file. The header error
  remains visible. Rebuild counts the recovered records in `sources.slack`.
  `--validate-checksums` skips these chunks.
- `evtx_dump info LOG` accepts the path directly. `info -i LOG` still works.
  `evtx_dump --overwrite` replaces the file named by `-f` without prompting.
  The original `--no-confirm-overwrite` spelling still works.
- `EvtxParser::from_file` accepts an open `File` positioned at its start. On Unix
  the parser can read regular files in parallel.
- Cache I/O, WEVT manifest parsing and rendering now work with default features
  disabled. Enable `wevt_templates` for PE extraction and provider messages.
  Only `evtx_dump` needs `glob`. `EvtxChunkHeader` and `ChunkFlags` implement
  `Clone`, and `ChunkFlags` also implements `Copy`, `PartialEq` and `Eq`.

### Changed

- A chunk reads the names of its string table the first time a record looks one up, instead of
  when the chunk is opened, so a chunk whose records all render from programs compiled in other
  chunks never reads it. While a logger shows warnings, the table is still read when the chunk
  is opened, so its warnings come at the same time as before. Names in plain ASCII, the usual
  case, also decode faster.
- On Unix, with more than one thread, the worker threads read the whole chunks of a regular
  file opened with `EvtxParser::from_path` or `EvtxParser::from_file` themselves, at their
  offsets, instead of waiting for one thread to read each chunk. They read through the parser's
  own handle to the file without moving its position, and the parser opens no other handle to
  it. `evtx_dump` reads its input this way, also when it copies stdin to a temporary file.
  Records and errors come in the same order as before. Other readers and platforms read
  as before.
- The XML and JSON record iterators now render repeated templates directly from the
  record bytes when the same chunk already has a compiled template. The decoder also
  checks the types of complete substitution descriptors together.

- The parser does less work when rendering templates as XML and JSON. It skips the search
  for nested elements when a template instance contains only scalar values. The chunk renderer
  also reuses checks on repeated value descriptors while reading each record's own values.

- The renderer formats single-digit integers and hexadecimal values faster.
  It also finds the end of UTF-16 strings four code units at a time.

- XML and JSON rendering is faster for records that start like the record before them,
  such as the `System` element of most logs. When a record has the same template and value
  types as the record before it, and only fixed-width values or SIDs before its event data, the
  renderer copies the earlier record's text up to the event data and formats again only the
  values that changed. The output is unchanged.

- XML and JSON rendering can be faster when UTF-16 strings repeat within a chunk.
  For strings of 9 to 96 code units, compiled templates can reuse up to 96 bytes of
  rendered text per string. The output is unchanged.

- XML and JSON rendering is faster for short ASCII values that need no escaping
  and for templates with many short pieces of fixed text.

- The record iterators and `evtx_dump` now reuse a 64 KiB input buffer alongside each
  parse arena. After a full chunk passes validation, the next read can skip allocating
  and zeroing a buffer. `chunks()` and `into_chunks()` still return independently owned chunks.

- `evtx_dump --separate-json-attributes` and the matching library setting now render
  simple templates directly in JSON. Records with ambiguous keys, arrays or complex
  nesting still use the record tree. The output and resource limits stay the same.
- Carving collapses copies with matching live records. It keeps distinct slack
  from complete chunks and from shorter copies that still contain a whole
  deleted record. A cut copy must match up to the break and on every whole
  record after it.
  The virtual file appends chunks for lone records and includes them in its size
  and header. These chunks include template tables and Windows record alignment.
- `evtx_dump --carve` can succeed with only lone records. It reports records lost
  during planning or writing once each and exits with 3 on partial recovery.
- `EvtxParser` still defaults to a single thread. `num_threads(0)` selects the Rayon
  pool size when iteration starts.

### Fixed

- `evtx_dump` rewords the carving and incomplete output summaries on stderr.
  Counts of one chunk, record, template, manifest or byte use the singular.
  A separate line counts isolated records with missing templates. The `info`
  summary also says `1 record`. The event stream and JSON reports are unchanged.
- `evtx_dump` rejects input paths and options before a subcommand that would
  otherwise ignore them. Put the subcommand first.
- Inside Rayon, `EvtxParser` and `CarvedEvtx` parse on the calling worker
  so concurrent readers cannot block the entire pool. The `multithreading` feature
  now requires Rayon 1.7 or later.
- Damaged sizes and template offsets can no longer wrap on 32-bit targets.
  For a reversed ID range the parser now resynchronizes without an ID restriction
  and continues to the end of the records.
- With `recover_records` enabled, the record iterators now look for records inside a
  recovered record that failed to render, as `evtx_dump` and rebuild already do. They
  also resume scanning after a failed string or JSON conversion or an error from a
  `serialized_records` callback. The callback can now see records whose bytes overlap.
  Any side effects of earlier calls remain.

## [0.16.1 - 2026-12-05]

0.16.0's release build failed, so 0.16.0 never reached crates.io: this is the first
published release of its changes. Read [0.16.0's
notes](https://github.com/omerbenamram/evtx/releases/tag/v0.16.0) before upgrading: their
Breaking changes section says what to change.

### Fixed

- The release build of `evtx_dump` for Linux and macOS works again. `build_pgo.sh` profiles
  `evtx_dump` on the sample logs. Since 0.16.0 `evtx_dump` exits with status 3 for a damaged
  log, and the script stopped at the first one. The script now accepts status 3, and CI runs
  it on Linux and macOS for every pull request.

## [0.16.0 - 2026-12-05]

evtx 0.16.0 carves EVTX chunks out of raw data (`evtx_dump --carve`), adds the event message
text that Event Viewer shows (`--messages`), and drops `winstructs` and `chrono`. It fixes many
ways a damaged or crafted log could lose records, render the wrong data or give output that
isn't well-formed. Read Breaking changes before upgrading. It ships with `utf16-simd` 0.2.1.

### Breaking changes

- `EvtxError` has a new variant, `NotAnXmlName`, for a record with a name that can't be
  written (see Fixed).
- `ChunkError` has a new variant, `FailedToReadChunk`, which holds the reader's error. A read
  that fails used to be reported as `IncompleteChunk` ("Reached EOF"), which now only means
  that the file ends before the end of a chunk's header.
- `ChunkError::FailedToBuildStringCache` is gone: a damaged string table no longer fails its
  chunk (see Fixed).
- evtx no longer depends on `winstructs` (and through it on `chrono`). GUIDs
  are now `evtx::Guid` instead of `winstructs::guid::Guid`: in
  `binxml::BinXmlTemplateValues::template_guid`, `DeserializationError::FailedToDeserializeTemplate`
  and the `wevt_templates` types. It has the same `new`, `from_buffer`,
  `from_reader` and `Display` (upper-case, `54849625-5478-4994-A5BA-3E3B0328C30D`),
  plus `from_bytes` and `parse`, and it is `Copy`. It does not implement `serde::Serialize`;
  use `to_string()`.
- `WevtManifestError::InvalidGuid` is removed: reading a GUID from 16 bytes
  can't fail, so it was never returned.
- `BinXmlValue`'s `Display` gives the value's text as it is. It gave the text escaped for a
  JSON string, so a quote came out as `\"` and a newline as `\n`. Code that built JSON from
  `to_string()` must escape the text itself (or use `serde_json`).
- `MtaError` has a new variant, `SharedRecord`, for an `.MTA` section whose records share
  bytes (see Fixed).
- `WevtCacheFileError` has a new variant, `InvalidEntry`, for a `.wevtcache` entry whose `CRIM`
  manifest does not parse.
- `evtx_dump` exits with status 3 when records or chunks could not be read (or, with
  `--carve`, bytes of the source), after writing all it could read and saying how much is
  missing. It exited with 0, as for a log it read all of, so a script could not tell. Status 1
  is still a failure that stops the run, and 2 arguments that are refused.

### Added

- `evtx_dump --carve` parses the EVTX chunks found anywhere in raw data (a disk image,
  unallocated space, a memory dump, or a log whose file header is gone), skipping exact copies
  of a chunk. With `-v` it lists where each one was found, and `--recover-records` also carves
  their slack. In the library, `evtx::carve::CarvedEvtx` scans a `Read + Seek` source and reads
  as a virtual EVTX file that `EvtxParser::from_read_seek` takes. A chunk counts when its header
  fields are in range and its header CRC32 matches or a record starts right after it. Carving an
  image built from every sample log, with noise between them and half of their file headers
  dropped, gives the same set of records as parsing each log. Where the source can't be read
  (a bad sector), the scan gives up that 4 KiB page and goes on: `evtx_dump` says how many
  bytes it skipped, and `CarvedEvtx::unreadable_bytes()` gives the count. A chunk with such a
  hole ends at it. A source of which nothing can be read (a directory, a device that is
  gone) is an error, and so is one where `evtx_dump --carve` finds no chunks.

- Event messages from provider binaries, as Event Viewer shows them, in the
  new `wevt_templates::messages` module. `MessageCatalog` reads the
  `WEVT_TEMPLATE` manifests and `RT_MESSAGETABLE` strings of binaries copied
  off a Windows system (a folder such as `System32` with its `en-US` `.mui`
  files, or single files), and `ParserSettings::messages` adds each record's
  message, with its data filled in, and its level, task, opcode and keyword
  names as a `RenderingInfo` element, like `--mta` does. Classic event
  sources (`MessageCatalog::add_classic_source`) and parameter files such as
  `msobjs.dll` (`%%1793` values, which are looked up only there, as Windows
  does) are supported. A binary's own message tables are read in the
  locale's language when it has them, and a `.mui` that doesn't parse is
  skipped with a warning. `evtx_dump --messages <PATH>` (and
  `--messages-locale`) does the same, and `-f` refuses to overwrite a
  `--messages` file. Records then render through their
  tree, several times slower. On the Security sample with `adtschema.dll`,
  56 of 59 messages match the ones Windows wrote to its `.MTA` file exactly;
  the other 3 need `msobjs.dll`, which the samples don't have.
- `wevt_templates::extract_resources` reads any PE resource type (as
  `PeResource`s), and `RT_MESSAGETABLE` names the message table type.
- `wevt_templates::WevtCache::load` reads a `.wevtcache` file into a `WevtCache`,
  `wevt_templates::manifest::CrimManifest::templates` iterates over all `TEMP` definitions across
  a manifest's providers, and `EVTX_FILE_HEADER_SIZE`, `EVTX_CHUNK_SIZE` and
  `EVTX_CHUNK_HEADER_SIZE` export the EVTX header and chunk byte sizes.

### Changed

- The crate on crates.io holds only `src/`, the Markdown files of `docs/`, the README, this
  changelog and the licences, which makes it about 0.25 MB compressed where 0.15.1 was 4.1 MB.
  Everything else stays in the repository alone: the integration tests (no test could run from
  the crate, as the sample logs were never in it), the Windows DLLs under `samples/dlls`, the
  scripts and build scripts, `MS-EVEN6.md`, `RELEASING.md`, the images and the CI workflows.

### Fixed

- `utf16-simd`: `Scratch::escape_*_utf16le`, `escape_*_utf16le_into` and
  `escape_json_utf16le_to_vec` clamp `num_units` to the complete code units in the input slice
  before sizing their output buffer, instead of panicking on capacity overflow when `num_units`
  exceeds `utf16le.len() / 2`.
- Web viewer (`evtx-wasm`): wrapped circular logs import starting at the chunk with the lowest
  record ID (matching `EvtxParser::chunks`) while still naming each chunk's physical slot in
  warnings, and a final chunk cut off after its 512-byte header imports the records that fit
  alongside a truncation warning.
- `evtx_dump --events 5-3`, a range that ends before it starts, is refused. It printed nothing
  and succeeded.
- `evtx_dump --events` no longer prints the errors of records it leaves out, where the error
  names its record and `--stop-after-one-error` is not set. An error that can't name its
  record (a damaged chunk or record header) may be of a record that was asked for, and is
  still reported.
- `evtx_dump extract-wevt-templates` fails for an `--input` that doesn't exist, for a
  directory given without `--recursive`, and when its inputs come to no file at all. It wrote
  an empty cache (over an existing one, with `--overwrite`) and succeeded. It reads a file or
  a directory once whatever name it is reached by, so a link back up the tree no longer has
  the recursive walk go round until paths are too long.
- `evtx_dump` warns when `--mta` is given with `--carve` or `--recover-records`. An `.MTA`
  file finds an event's message by its record's position and `EventRecordID`, so a carved or
  recovered record that is not an event of the file's log can get another event's message.
  The `--mta` help, `ParserSettings::mta` and `docs/mta.md` now say that the file must be the
  log's own.
- `.MTA`: a crafted file of 200 KB could take 2 GB to refuse or to load. A page chain that
  came back to a page, or slots that all named one record, had the same bytes read and
  decoded again and again; and a publisher's table kept a copy of its string for every
  entry. The pages and records read may no longer be longer together than their section
  (`PageLoop`, or the new `SharedRecord`), and table entries share their string.
- A record with a BinXML value that can't be read fails in `evtx_dump` and the chunk
  renderers (`chunks_xml_bytes`, `chunks_json_bytes`) too when its template doesn't use the
  value. They rendered such a record, where `records()` and `records_json()` failed it, so
  the two gave different record sets for the same file.
- JSON: a record whose template puts a BinXML value with an element in it in an attribute
  fails, as it does in XML (`element node inside attribute value`). JSON output wrote the
  element as `null` and dropped the value.
- A value of type BinXML whose stream builds nothing (only its end, or only fragment
  headers) is NULL, as one with no bytes is. In XML a compiled template took it for an
  element and broke the line for it (`<X>`, newline, `</X>`), where the tree walker wrote
  `<X></X>`. In XML and JSON an element that depends on such a value is now left out.
- XML: a crafted record could still give output that isn't well-formed:
  - A character XML doesn't allow (a C0 control other than tab, LF and CR, U+FFFE, U+FFFF) is
    now `_` in a CDATA section and in a processing instruction's data, as it already was in
    text. A character reference to one (`&#1;`), or to a surrogate, is `_` too.
  - A `?>` in a processing instruction's data, which ended the instruction and had the rest
    read as markup, is written `? >`.
  - A reference to an entity other than the five XML defines is written as its text
    (`&amp;name;`), which is what JSON has for it. A record can't declare an entity.
  - A processing instruction named `xml`, which XML reserves, fails its record in XML.
- JSON: a character reference to a surrogate is U+FFFD, as an unpaired surrogate in text is.
  It was the text `&#55296;`.
- A template value is read from its own bytes only, the count its descriptor gives. One that
  needs more (a UInt32 of two bytes, a SID whose sub-authority count runs past its size) was
  read out of the next values' bytes, and every value after it from the wrong place, so the
  record rendered with data that was not its own. Now:
  - such a value fails its record with `DeserializationError::Truncated`;
  - a string array whose last string has no NUL ends with its bytes (it read on to the next
    NUL, wherever that was), as an ANSI string array already did;
  - a value with no bytes at all, of a type that has a width, is no value (NULL).

  A value with bytes to spare is read as before, and the next starts after them. No sample
  log has any of these.
- JSON: an array value with one item, of an integer or Bool type, is a number or a bool, as
  each item of a longer array is. It was a string (`"5"`), so a field's JSON type depended on
  how many items its array had. An array of one item is now its item wherever an array of
  more is an element for each item (in every element but a template's root).
- JSON: in an `EventData` or `UserData` where a `Data` has a name, each `Data` is written
  under its name with its text for a value, and a `Data` that didn't fit that was dropped: one
  with text and no name (or an empty one), and the attributes of one with more than `Name`.
  Such a `Data` is now a member as any other element is: `"Data":"text"`, or
  `"Data":{"#attributes":{"Name":"B","Type":"t"},"#text":"text"}`. A `Data` with nothing to
  write is still left out. No sample log has such a `Data`.
- JSON: no two members of one object share a key any more. A repeated element name is
  numbered (`D`, `D_1`), and that number could be another member's name: `D`, `D` and `D_1`
  gave the key `D_1` twice, and so did a `Data` named as a sibling element, or as the
  `#attributes` key, and in `--separate-json-attributes` mode an element named `A_attributes`
  beside an `A` with attributes. A reader keeps one of two such members and loses the other.
  A name is now numbered on until its key is new (`D`, `D_1`, `D_1_1`). Only crafted records
  have such names: the output for all sample logs is unchanged.
- An element, attribute, entity or processing-instruction name that isn't an XML name (one
  with a quote, a space, `<`, `>`, `=` or a control character in it, or an empty one) now fails
  its record with the new `EvtxError::NotAnXmlName`. Names are written as they are, so a crafted
  log could close a tag or a JSON key early and have the rest of the name read as markup:
  a name of `x":1,"y` gave the JSON keys `x` and `y`, and one of `x y="1"` an XML attribute.
  Windows writes names from a provider's manifest, which are XML names.
- `EvtxRecord::template_instances()` now includes the template instances inside
  BinXML-typed values. It returned only the outer instance, the one that fills in `System`,
  for every Windows event, so the provider's own values (`EventData`, `UserData`) were out of
  reach. Each instance now has its template's GUID, also when the definition is stored
  earlier in the chunk.
- `evtx_dump apply-wevt-cache --evtx --record-id` rendered the provider's template with the
  values of the `System` instance (event 4902's `PuaPolicyId` printed `0`, not `0x35cb0`). It
  now takes the values of the record's instance of that template, or of its second instance
  when the GUIDs differ. `--template-instance-index` still picks one by hand.
- `evtx_dump dump-template-instances` prints every instance of each record, one line each,
  where it printed the `System` one only. `--template-instance-index` limits it to one.
- `evtx_dump -f <file>` no longer empties an existing output file when the run can't start.
  The file was created before the input was opened, so a mistyped input path, an input that
  isn't an EVTX file, or a `--wevt-cache` or `--mta` file that failed to load, left a
  zero-byte file where the last export had been. It is now created once all of them have
  been read.
- `evtx_dump -f` refuses an output file that is the input file, the `--wevt-cache` file or the
  `--mta` file, under any name (another spelling of the path, a symlink, a hard link). It
  used to empty the log before reading it.
- A log whose last chunk is cut off by the end of the file (an interrupted copy, a file
  recovered in part) lost that chunk's records without an error or a warning: `security.evtx`
  short of 1,000 bytes of its last chunk's free space gave 2,201 of its 2,261 records. The
  records that fit are now read, the record that the end of the file cuts into is an error, and
  a `warn!` names the chunk. A chunk whose header is cut off is still left out.
- An error from the reader while a chunk is read (a disk that can't be read, an exception from
  a Python file object) was reported as "Reached EOF while trying to allocate chunk", and its
  cause was dropped. It is now `ChunkError::FailedToReadChunk`, with the reader's error as its
  source.
- Chunk offsets are computed in 64 bits, so on 32-bit targets a log larger than 4 GiB no longer
  overflows (a panic with overflow checks, the wrong chunks read without).
- A chunk whose string table is damaged (a bucket offset past the end of the chunk, a name
  that can't be decoded) lost all of its records to `Failed to build string cache`, although
  records name their strings by offset and already read the ones the table doesn't list. The
  damaged chain is now left out and every record renders: one bad offset in the first chunk of
  `security.evtx` used to cost its 91 records.
- A `WEVT_TEMPLATE` manifest whose MAPS table points a map past the table's
  declared end no longer panics with an out-of-range slice (found by fuzzing).

## [0.15.1 - 2026-11-01]

0.15.0's Windows build failed, so 0.15.0 never reached crates.io: this is the
first published release of its changes. Read [0.15.0's
notes](https://github.com/omerbenamram/evtx/releases/tag/v0.15.0) before
upgrading: their Breaking changes section says what to change.

### Fixed

- `evtx_dump` built with `fast-alloc` links on Windows again. rpmalloc calls
  advapi32 functions without linking advapi32, and the dependency that had been
  bringing them in is gone.

## [0.15.0 - 2026-11-01]

Records now render as Windows renders them in many more ways, and all the
breaking changes of this round are in this one release. Breaking changes says
what to change when upgrading; the sections after it give the details.

### Breaking changes

Output, in XML and JSON, from every API and from `evtx_dump`:

- Timestamps have seven fractional digits (`2016-07-08T18:12:51.6816408Z`).
  Code that parses them with exactly six needs to accept seven.
- GUIDs are lowercase and in braces (`{54849625-5478-4994-a5ba-3e3b0328c30d}`).
- Elements that depend on a NULL value are left out, as Windows leaves them
  out: the `<Binary></Binary>` and `<Data></Data>` of values that were never
  set, and unset optional `System` fields. Code that reads them needs to handle
  their absence.
- In JSON, consecutive `Data` elements of one name are one member whose value
  is an array, and a name that comes back later is numbered `_1`, `_2`: in
  event 4648 of some logs, the second `LogonGuid` is `LogonGuid_1`.
- XML writes empty elements as `<X/>`, or as `<X></X>` when their content is
  empty, with nothing inside them when indented.
- Characters that XML doesn't allow are `_` in XML, and lone surrogates are `_`
  in XML and U+FFFD in JSON. utf16-simd 0.2.0 does the same.
- A log that has wrapped around comes out oldest record first.
- The walk over a chunk's records resyncs past a corrupt record header, so more
  records come out. With `recover_records`, the records that the resync skips
  come out as recovered.
- A record fails with an error once its output passes 16 MiB, or once its tree
  takes more than 2^18 nodes. The samples' records stay far below both.

API:

- `EvtxFileHeader` has `computed_checksum`, and `EvtxChunkData` has `number`,
  so struct literals of them need the new fields.
- `HeaderFlags` and `ChunkFlags` keep the bits evtx doesn't define: test flags
  with `contains`, since `==` compares those bits too.
- A record that can't be read fails with `EvtxError::FailedToReadRecordAt`,
  whose source is the error it used to fail with. `EvtxError`,
  `DeserializationError` (`OutOfBounds`, `InvalidRecordTimestamp`) and
  `ChunkError` (`InvalidChunkHeaderChecksum`, `InvalidFreeSpaceOffset`) have
  new variants, and `InvalidChunkChecksum` is now only for the records' CRC32.
- `BinXmlValue::FileTimeType`, `SysTimeType` and their arrays hold `FileTime`
  and `SysTime`, the values as stored. `to_timestamp()` gives a jiff
  `Timestamp` when jiff can represent the value. `AnsiStringArrayType` holds
  its strings.
- `ParserSettings` with different WEVT template caches no longer compare equal.

### Added

- `EvtxParser::header()` returns the file header, which was private. The
  header also has `computed_checksum`, the CRC32 of its first 120 bytes as
  read, and `validate_checksum()`, which compares it with the stored
  `checksum` unless `NO_CRC32` is set (the Application_no_crc32 sample's
  header sets it and stores 0). evtx never checked the header's CRC32. A file
  whose header fails the check is still read, since evtx finds chunks at fixed
  offsets, but the parser logs a warning and `evtx_dump` prints one.
  **Breaking:** code that builds an `EvtxFileHeader` with a struct literal
  needs the new field.
- `evtx_dump info -i <file>` shows what the file header and each chunk header
  say: the version, flags, chunk numbers, next record ID and CRC32 of the
  header, and each chunk's record numbers and IDs, flags, and header and
  records CRC32s, with empty and unreadable chunks marked, without parsing
  records. For triaging dirty, wrapped or damaged logs: security.evtx's dirty
  header says the next record ID is 2226, where its last chunk ends at 2261.
- `ChunkFlags`, the type of `EvtxChunkHeader::flags`, is exported, so that its
  flags can be named.

### Changed

- A log that has wrapped around comes out oldest record first, as Windows reads
  it: from the chunk that holds its lowest record ID to the end of the file,
  then from the start of the file. evtx read it in file order, so its newest
  records came first. The file header names the oldest chunk too, but a log
  that wasn't closed cleanly can be a chunk ahead of it, as the LiveId sample
  is, and Windows still starts at the oldest records. 5 of the samples change.
- Timestamps render with seven fractional digits, the 100 ns that a FILETIME
  counts, as Windows renders them: `2016-07-08T18:12:51.6816408Z` instead of
  `2016-07-08T18:12:51.681640Z`, which dropped the last digit. SYSTEMTIME
  values, which store milliseconds, render as `.7890000Z`, as in Windows. This
  covers XML and JSON, `TimeCreated` included, so code that parses evtx's
  timestamps with exactly six digits needs to accept seven.
- In JSON, `Data` elements that share a name no longer become duplicate keys,
  of which JSON parsers keep only the last. Consecutive ones, which an array
  substitution writes, one per value, become one member whose value is an
  array: `"UnicodeStrings":["a","","c,d"]` instead of
  `"UnicodeStrings":"a","UnicodeStrings":"","UnicodeStrings":"c,d"`. A name
  that comes back later is numbered `_1`, `_2` and so on, as repeated element
  names already are. Event 4648 in the Security_with_size_t and
  security_big_sample samples names both of its GUIDs `LogonGuid`, where the
  other samples name the second `TargetLogonGuid`, so the second is now
  `LogonGuid_1` and `LogonGuid` is the first, which parsers used to lose. XML
  is unchanged, and so are arrays of one value, which render as that value.
- Errors say where they are. A record that can't be read, such as one whose
  header is damaged, fails with `EvtxError::FailedToReadRecordAt`, which names
  its chunk and its offsets and has the error it replaces as its source:
  `Failed to read the record at offset 0x2060 of chunk 7 (file offset
  0x73060)`. The chunks that the parser reads keep their number in the file in
  `EvtxChunkData::number`, so errors name it when such a chunk is parsed on its
  own, with `EvtxChunkData::parse`; a chunk built with `EvtxChunkData::new`
  doesn't know it, and says `of its chunk`. A position past the end of the data
  reads `NullType Descriptor at offset 78404 is past the end of the data (65536
  bytes)` (`DeserializationError::OutOfBounds`) instead of `buffer too small
  for NullType Descriptor at offset 78404 (need 0 bytes, have 0)`, and a record
  header whose timestamp is out of range fails with `InvalidRecordTimestamp`,
  which gives the FILETIME, instead of `InvalidDateTimeError`. **Breaking:**
  code that matches on such a record's error finds it under
  `FailedToReadRecordAt`, exhaustive matches on `EvtxError` and
  `DeserializationError` need the new variants, and code that builds an
  `EvtxChunkData` with a struct literal needs its `number`.
- `BinXmlValue`'s FILETIME and SYSTEMTIME variants hold the stored value, a
  `FileTime` or a `SysTime`, instead of a jiff `Timestamp`, so that values jiff
  can't represent still render. `to_timestamp()` converts them.
- `BinXmlValue::AnsiStringArrayType` holds its strings, as a `&[&str]`.
- `evtx_dump` starts each chunk's output buffer as big as the largest a chunk of
  the log has needed so far (from 128 KiB up to 1 MiB), instead of at 128 KiB.
  Most Security chunks render about 160 KiB of XML, and growing the buffer
  copies it unless the allocator has free space right after it, so the cost of
  a dump depended on heap layout: up to 6.5% more instructions on a 30 MB
  Security log.

### Fixed

- A chunk whose string table couldn't be read was reported as `Failed to parse
  chunk number N` with N its place among the chunks read, not its number in the
  file. The two differ after an empty chunk and in a log that has wrapped
  around.
- GUIDs render as Windows renders them, lowercase and in braces:
  `{54849625-5478-4994-a5ba-3e3b0328c30d}` instead of
  `54849625-5478-4994-A5BA-3E3B0328C30D`. This covers GUID values in XML and
  JSON, the provider's `Guid` and the `ActivityID` included. A GUID that a
  template holds as text keeps its case. Code that matches evtx's GUIDs as text
  needs to accept the new form.
- XML writes empty elements as Windows does: `<Provider Name="P"/>` for an
  element the template closes empty, and `<Data Name="x"></Data>` for one whose
  content is empty. Indented output used to put a newline and indentation inside
  them, which XML parsers read as text. JSON is unchanged.
- An element whose template makes it depend on a value (its DependencyId) is
  left out when that value is NULL, as MS-EVEN6 requires and Windows does. This
  removes the `<Binary></Binary>` and `<Data></Data>` that classic events wrote
  for values that were never set, and optional `System` fields left unset. An
  element left with no children renders empty, as `<EventData></EventData>` in
  XML and `"EventData": null` in JSON. An empty string still renders as an
  empty element, as in Windows. This covers XML and JSON.
- A record holding a FILETIME or SYSTEMTIME value that jiff can't represent
  failed with `InvalidDateTimeError`: a FILETIME from 9999-12-30T22:00 UTC on,
  and a SYSTEMTIME with a field out of range. Such values now render as Windows
  renders them. Years past 9999 keep their last four digits, a FILETIME past
  `i64::MAX` renders as `0000-00-00T00:00:00.0000000Z`, and an invalid
  SYSTEMTIME as `1601-01-01T00:00:00.0000000Z`, as an unset one already did.
  10 records of the Windows types sample failed this way.
- A record holding an array of ANSI strings, which Windows stores for a
  `win:AnsiString` field with a `count`, failed because evtx didn't implement
  that value type. Each string now renders as an element of its own, as Windows
  renders them. 3 records of the Windows types sample failed this way.
- A record whose template holds a CDATA section or a character reference failed,
  because evtx didn't implement those BinXML tokens. XML now writes them as
  `<![CDATA[...]]>` and `&#65;`, and JSON gets their text. A `]]>` inside a
  CDATA section splits it in two, so the XML stays well-formed. With this, every
  record of the Windows types sample renders.
- XML output wasn't always well-formed: C0 controls other than tab, LF and CR,
  and U+FFFE and U+FFFF, went into it as they were, and XML parsers reject them.
  Each now renders as `_`, as Windows renders them. A lone UTF-16 surrogate was
  dropped: it now renders as `_` in XML, as in Windows, and as U+FFFD in JSON,
  which already escaped controls. 5 records across the samples weren't
  well-formed XML, and now every record is. utf16-simd 0.2.0 makes the same
  change in its XML, JSON and raw output.
- A chunk whose string table links back to a string it has already listed, as
  a damaged or crafted chunk can, made the parser loop forever: only a string
  that links to itself ended the walk. Any string already read now ends it.
  Found by fuzzing.
- Reading a `.wevtcache` file trusted each entry's length and allocated that
  many bytes before reading, so a 25-byte crafted file could request ~4 GiB.
  An entry longer than the rest of the file is now rejected with
  `EntryLengthTooLarge` before anything is allocated (#334).
- The WEVT manifests in `.wevtcache` files and DLLs could abort the process the
  same way: a TTBL table, or a CHAN, KEYW, LEVL, OPCO, TASK or EVNT table of
  size 0, reserved room for as many entries as its count claimed, up to
  4 billion, before reading any. Those tables now reserve no more entries than
  the manifest has room for.
- A BinXML value holding more than one element kept only the first. Windows
  writes such values: in the Shell-Core sample, events 161 and 968 hold their
  event data and then a `RenderingInfo` element, which evtx dropped. Every
  element now renders, in XML and JSON, as Windows renders them.
- A BinXML value holding no element rendered as an empty `Event` element
  (`"Event": null` in JSON), as in record 17 of the LanguagePackSetup sample. It
  now renders nothing.
- A corrupt or zeroed record header ended its chunk: the live records after it
  were lost unless `--recover-records` was set. In every mode, the walk now
  reports the bad header and resyncs on the next record whose ID is in the chunk
  header's range, which brings back 166 records in the samples. With
  `--recover-records`, every record carved before the free space used to count
  as live. The ones the resync skips, such as records of the log's other pass
  over a chunk, now come out as recovered, and the 23 of them whose templates
  were overwritten are skipped like other carved noise instead of reported as
  errors.
- A crafted record could make evtx do work exponential in its size: a template
  that uses a value in several places, whose value holds another instance of
  the template, and so on a few levels down. A 600-byte record rendered to
  600 MB of XML, and the records API could take hours to start rendering such a
  record. A template that uses one long value or one long name thousands of
  times, or many instances of such a template, could also render a record to
  gigabytes, and an array of thousands of items deep in a record to hundreds
  of megabytes. A record now fails with an error once its output passes
  16 MiB, whichever API and format renders it, and the records API no longer
  stalls. Records that render the slower way, from their tree, also fail once
  building and walking the tree take more than 2^18 nodes, counting a value's
  nodes once for each place the value is used: elements with thousands of empty
  attributes render nothing, and kept evtx busy for a minute per record. Records
  take that way when their templates don't compile, in JSON with
  `--separate-json-attributes`, and in the records API with an `.MTA` file. The
  faster way renders each value once, so its output bounds its work.
- The slower way built a record's whole tree before it rendered any of it, so a
  crafted record could take gigabytes before a cap stopped it. A 62 KB record
  that places a value of 3,000 elements 8,000 times took 1.7 GB, and a 558-byte
  record with 6 arrays of 16 items in one element, which repeats the element for
  each combination of items, took 20 s and 7 GB. A BinXML value in a template
  can hold instances of other templates, which become part of the template: a
  2 KB record of 25 templates that each hold two instances of the one before
  took 4.8 GB and aborted. Building a record now counts toward its nodes as it
  goes, the templates it instantiates and the instances they hold included, so
  these records fail within 0.03 s and 20 MB. A record's tree takes at most
  about 30 MB, and the samples' records build at most 198 nodes.
- Records share their chunk's templates, so hundreds of small records in a
  crafted chunk could each render close to 16 MiB, and both the records API and
  evtx_dump hold a chunk's output until its last record: a 68 KB file needed
  9 GB and aborted. A pass over a chunk now renders up to 64 MiB, failed
  records included, and builds and walks up to 2^20 nodes the slower way. Once
  less than one record's worth is left, the chunk's later records fail with an
  error. The samples' chunks render at most 234 KB.
- A record whose values nest elements more than 512 levels deep overflowed the
  stack and aborted the process. It now fails with an error, unless evtx
  renders it from a compiled template, which doesn't recurse per element and
  renders it in full. A template whose elements nest more than 512 levels deep,
  counting the instances that a BinXML value in it holds, now fails with an
  error whichever way it renders: compiling or instantiating it recurses once
  per level, and an 8 KB record of such a template overflowed the stack in both
  APIs.
- Crafted templates could make evtx keep hundreds of megabytes of compiled
  templates per chunk for the rest of the parse. Each chunk now compiles at
  most 16 MiB of them and renders the records that would need more the slower
  way, and at most 64 MiB are kept for reuse across chunks.
- A BinXML value used in two places of its template, at different depths, was
  indented in both as in the last one.
- In JSON, an element with more than 65,536 children of one name numbered them
  from the start again, repeating keys. Debug builds panicked. Numbering the
  children of an element with thousands of names took time quadratic in their
  number.
- A chunk that failed a checksum check reported
  `ChunkError::InvalidChunkChecksum { expected: 0, found: 0 }`, whichever check
  failed. The error now says which: `InvalidChunkHeaderChecksum` for the
  header's CRC32 and `InvalidChunkChecksum` for the records', both with the
  stored and computed values, or `InvalidFreeSpaceOffset` when the header's
  free space offset is outside the chunk, so the records' CRC32 can't be
  computed. **Breaking:** `ChunkError` has these two new variants.
- File and chunk headers dropped the flag bits evtx doesn't define, so the
  post-Security sample's header, whose flags are 0x1b970000, read as having no
  flags. `EvtxFileHeader::flags` and `EvtxChunkHeader::flags` now keep every
  bit.
- `ParserSettings` equality ignored the WEVT template cache, so settings with
  different caches compared equal. Caches now compare by identity, as `.MTA`
  files do.
- `evtx_dump` built without the `multithreading` feature warned at every run
  that threads were turned on. It now warns only when `-t` asks for more than
  one thread.
- Docs: the `--events` help said it counts records from the start of the file
  ("offseted reltaive to file"); it filters by event record ID. The README said
  threads could reorder records, but the records come out in the same order
  with any number of threads. `EvtxParser::from_buffer`'s doc said it loads
  from a path.
- `evtx_dump` piped into a reader that stops early, such as `head`, ended with
  `Error: Broken pipe (os error 32)` and exit status 1, and
  `dump-template-instances` panicked. They now stop quietly, with status 0.
- `evtx_dump` didn't flush its output before exiting, so a failure to write the
  last of it, such as a full disk, was lost and the exit status was 0. It is
  now an error.

### Security

- Refreshed lockfiles to clear Dependabot alerts: `crossbeam-epoch` 0.9.21
  (RUSTSEC-2026-0204) and `anyhow` 1.0.104 (RUSTSEC-2026-0190), `rkyv` 0.8.18 in the
  `utf16-simd` benches, and `zod` 4.6.7, `vite` 8.3.5, `vitest` 5.0.5 and
  `source-map-js` 1.2.2 in the web viewer.

## [0.14.0 - 2026-10-29]

### Added

- `evtx::mta` reads the localized strings Windows saves next to an exported log
  in `LocaleMetaData\<log>_<LCID>.MTA` (*Save All Events As* with display
  information in Event Viewer, or `wevtutil al`). With `ParserSettings::mta` or
  `evtx_dump --mta <file>`, every record whose publisher is in the file gets a
  `RenderingInfo` element with its message and its level, task, opcode and
  keyword names, matched to events the way Windows matches them.
  `MtaFile::rendering_info` looks the strings up without rendering. See
  `docs/mta.md`. Thanks @dev-joss for the original work and samples in #284.

### Fixed

- JSON output could repeat a key when an element held two substitutions whose
  nested templates (or other BinXML fragments) had elements with the same name.
  Such templates now render through the materialized path, which numbers
  repeated names (`Name`, `Name_1`) as it does elsewhere (#302).

## [0.13.0 - 2026-10-22]

### Added

- `ParserSettings::recover_records` / `evtx_dump --recover-records` carve stale
  records from unallocated chunk space: cleared chunks (reset header, old data)
  and the slack past a chunk's last record. A hit needs the record magic and a
  matching trailing size copy. Carved records have `recovered: true` (on
  `EvtxRecord` and `SerializedEvtxRecord`); the record iterators skip ones that
  fail to parse or render. `evtx_dump` marks them with `Record N (recovered)`, a
  top-level `"recovered": true` in JSON, and `<!-- recovered -->` in XML. With
  recovery on, the walk also resyncs past a corrupt record; records found that
  way before `free_space_offset` stay live and their errors are reported.
  Thanks @forensicmatt for the original work in #189.
- **Breaking:** `SerializedEvtxRecord` has a new `recovered` field.

### Changed

- **Breaking:** ANSI strings are decoded with `encoding_rs` instead of the
  unmaintained `encoding` crate
  ([RUSTSEC-2021-0153](https://rustsec.org/advisories/RUSTSEC-2021-0153), #304).
  `ParserSettings::ansi_codec` and the WEVT template render helpers now take
  `evtx::AnsiCodec` (`&'static encoding_rs::Encoding`). `evtx_dump --ansi-codec`
  accepts an Encoding Standard label and still defaults to `windows-1252`.
  Default windows-1252 output is unchanged. Labels follow the WHATWG Encoding
  Standard, so `ascii` and `iso-8859-1` resolve to windows-1252. Code pages
  outside that standard (`big5-2003`, `hz`, `mac-cyrillic`, `mac-roman`,
  `pua-mapped-binary`, and OEM pages such as `cp437`) are no longer accepted.
- Updated `sonic-rs` to 0.5.10 (#317).

### Fixed

- Preserve bool substitution values other than 0/1 (Windows stores bitmasks in
  some bool fields) as their raw integer in XML and JSON instead of coercing
  them to `true`. Bool arrays containing such values render as integer arrays.
  ([#289](https://github.com/omerbenamram/evtx/issues/289))

### Security

- Removed the unmaintained `encoding` dependency (RUSTSEC-2021-0153).

## [0.12.3 - 2026-09-22]

### Changed

- Record rendering reuses validated substitution values, nested templates, and
  fragments instead of decoding them again. Validation still completes before
  records are yielded, and unsupported compiled shapes reuse the retained values
  when building the fallback tree.
- Reduced compiled-renderer overhead with indexed program caches, cheaper slot
  access, fused JSON literal/value operations, and shared UTF-16 NUL scanning.
- Updated `utf16-simd` to 0.1.1, which inlines the scalar UTF-16 escaping path.

### Fixed

- Preserve XML and JSON output when a string-array substitution is used both at
  an expansion site and in a scalar position: fall back to materialization so
  every occurrence expands correctly.
- Reject truncated substitution descriptor tables before allocating value
  storage, preventing excessive allocation from malformed substitution counts.
- Widen string-table name lengths before calculating byte sizes, preventing
  overflow and incorrect cursor movement on malformed input.

**Full Changelog**: [`v0.12.2...v0.12.3`](https://github.com/omerbenamram/evtx/compare/v0.12.2...v0.12.3)

## [0.12.2 - 2026-06-13]

### Changed

- Templates now compile once into pre-rendered output text plus a short list
  of fill-in-the-value instructions, and records render by running that
  program directly over their raw value bytes (no intermediate value enums,
  no per-record tree walk). Compiled templates are cached per parser run and
  shared across worker threads, so a file's templates compile once instead of
  once per chunk. Versus 0.12.1 this makes single-threaded dumps ~3.0x (JSON)
  and ~3.2x (XML) faster and multi-threaded dumps ~2.2x faster on a 30 MB
  Security log, with byte-identical output (verified across 27 sample logs in
  all five output modes).
- String-array substitutions (the `<Data>` element repetition in System and
  Application logs, 17-23% of their records) render on the compiled path too:
  Application.evtx dumps ~2.1x faster than 0.12.1.
- There is one rendering implementation left: records the compiled path
  rejects (exotic value types, malformed value tables,
  `--separate-json-attributes`) are parsed into a tree and rendered by the
  same code that compiles templates, so both paths produce identical bytes by
  construction. The render-direct machinery and the standalone XML/JSON
  emitters from 0.12.0 are gone (~1,500 lines), and the per-record
  `into_xml`/`into_json` APIs got faster by using the compiled cache.

### Security

- Bounded BinXML recursion on crafted input: nested template-instance chains
  and element depth are now capped (64 nesting levels / 512 open elements),
  turning a potential stack-overflow crash on malicious files into a parse
  error. Real-world records nest one or two levels.

### Added

- `docs/compiled-templates.html` - a write-up of how template compilation
  works, with a byte-level worked example and benchmark history.

**Full Changelog**: [`v0.12.1...v0.12.2`](https://github.com/omerbenamram/evtx/compare/v0.12.1...v0.12.2)

## [0.12.1 - 2026-06-11]

### Added
- Restored the byte-oriented WEVT template render helpers `wevt_templates::render_temp_to_xml` and `wevt_templates::render_temp_to_xml_with_values`, removed in 0.12.0. They are the public counterpart of `extract_temp_templates_from_wevt_blob` (which hands out raw `TEMP` bytes) and are used by [pyevtx-rs](https://github.com/omerbenamram/pyevtx-rs).

**Full Changelog**: [`v0.12.0...v0.12.1`](https://github.com/omerbenamram/evtx/compare/v0.12.0...v0.12.1)

## [0.12.0 - 2026-06-11]

### Changed
- Rendering/pipeline overhaul: records render directly from cached templates, chunks stream through a bounded multi-threaded pipeline, and output is written one buffer per chunk. On a 31 MB Security log this makes single-threaded JSON dumps ~18% faster, XML ~16% faster, and multi-threaded dumps more than 2× faster than 0.11.2.
- **Breaking:** internal plumbing is no longer part of the public API: the BinXML IR builder, `model::ir` internals (tree/arena types are now `pub(crate)` or `#[doc(hidden)]`), the chunk string cache, and the `.wevtcache` wire-format types (`WevtCacheHeader`, `WevtCacheEntryHeader`, `MAGIC`, `VERSION`). Various internal constructors, accessors, and token-struct fields were demoted to `pub(crate)`. The supported surface — `EvtxParser`, `ParserSettings`, `SerializedEvtxRecord`, the chunk/record carving APIs, header types, `err`, and the `Timestamp`/`Offset`/`RecordId` re-exports — is unchanged.

### Fixed
- JSON rendering of `EventData` with many uniquely-named elements no longer risks duplicate `_N`-suffixed keys (the unique-name table now spills to the heap instead of degrading).

### Removed
- **Breaking:** removed the `model::ir_visit` visitor module and deleted unused public items: `FileOffset`, `err::SerializationResult`, the `unimplemented_fn!` macro, `ParserSettings::should_validate_checksums`/`get_num_threads`, `BinXmlValue::from_binxml_stream_in`/`deserialize_value_type_in`, `model::ir::Text::as_utf8`/`as_utf16`, `StringCache::len`, and `WevtCacheHeader::SIZE`/`WevtCacheEntryHeader::SIZE`.

**Full Changelog**: [`v0.11.2...v0.12.0`](https://github.com/omerbenamram/evtx/compare/v0.11.2...v0.12.0)

## [0.11.2 - 2026-03-22]

### Added
- Re-export `Timestamp` and `Offset` from the crate root to simplify downstream timestamp handling.

### Fixed
- Stop iterating a chunk after detecting a record whose `data_size` points past the chunk boundary, avoiding an infinite loop on malformed EVTX input.
- Fix a missing closing quote in the README `evtx_dump` + `fd` XML example.

**Full Changelog**: [`v0.11.1...v0.11.2`](https://github.com/omerbenamram/evtx/compare/v0.11.1...v0.11.2)

## [0.11.1 - 2026-02-06]

### Security
- Updated `time` to `0.3.47`.
- Updated `bytes` to `1.11.1` (root crate and `utf16-simd` lockfile).

**Full Changelog**: [`v0.11.0...v0.11.1`](https://github.com/omerbenamram/evtx/compare/v0.11.0...v0.11.1)

## [0.11.0 - 2026-01-03]

### Breaking changes (WEVT_TEMPLATE cache)
- The offline WEVT template cache is now a **single `.wevtcache` file** (directory + `index.jsonl` is no longer supported).
  - `evtx_dump extract-wevt-templates --input <provider.{dll,exe,sys}> --output /tmp/wevt_cache.wevtcache --overwrite`
  - `evtx_dump --wevt-cache /tmp/wevt_cache.wevtcache <log.evtx>`
- `WevtCache` is now **pure in-memory** (no internal filesystem I/O). Load cache blobs at your boundary and pass an `Arc<WevtCache>` into `ParserSettings`.
- CLI flag renames:
  - `--wevt-cache-index` → `--wevt-cache`
  - `apply-wevt-cache --cache-index` → `apply-wevt-cache --cache`

### Fixed
- Fix MAPS parsing for providers whose MAPS offsets are not monotonic (e.g. `wevtsvc.dll`).
  - Parse maps deterministically (implied first map + offsets array order).
  - Use each VMAP’s declared `size` field (no “next offset” boundary guessing / sorting).

### Added
- Git-LFS tracked DLL/EXE fixtures under `samples/dlls/` + insta snapshot tests for canonical WEVT_TEMPLATE extraction stats (validated against libfwevt via pyfwevt).

**Full Changelog**: [`v0.10.0...v0.11.0`](https://github.com/omerbenamram/evtx/compare/v0.10.0...v0.11.0)

## [0.10.0 - 2025-12-31]

### Highlights
- **~3× faster** JSON/XML rendering compared to `0.9.0`, powered by the new IR + streaming renderers.
  - On `samples/security.evtx` (single-threaded): JSONL **45.4ms → 16.5ms** (~2.76×), XML **33.2ms → 11.3ms** (~2.95×).
- **WEVT_TEMPLATE support** (optional `wevt_templates` feature): extract templates from provider binaries and use an offline cache as a fallback when EVTX embedded templates are missing/corrupt.
- **EVTX Web**: a WebAssembly-powered viewer (see PR #252).

### Breaking changes (API + behavior)
- Removed the token-tree output API:
  - `BinXmlOutput`, `XmlOutput`, `JsonOutput`, and `EvtxRecord::into_output(..)` were removed.
  - Use `EvtxRecord::into_xml()`, `EvtxRecord::into_json()`, or `EvtxRecord::into_json_value()` instead.
  - If you need structured access, use the new IR types under `evtx::model::ir`.
- `EvtxRecord` is now IR-based:
  - `EvtxRecord::tokens` (and `evtx::model::{deserialized, raw, xml}`) were removed/replaced.
  - Records now carry `tree: evtx::model::ir::IrTree` (plus `binxml_offset/binxml_size`).
- `EvtxRecordHeader::record_data_size()` now returns `Result<u32>` and can error on corrupted `data_size` values.
- `EvtxChunk` no longer exposes the old `TemplateCache` (`template_table`); chunk parsing/rendering is now driven by the IR + template instantiation cache.
- Timestamps switched from `chrono::DateTime<Utc>` to `jiff::Timestamp` in `EvtxRecord`, `EvtxRecordHeader`, and `SerializedEvtxRecord`.
- Error type changes (affects `match` statements):
  - `EvtxError::FailedToParseChunk` now carries `Box<ChunkError>`.
  - `DeserializationError` IO variants were renamed (`UnexpectedIoError` → `IoWithContext`, `RemoveMe` → `Io`) and new WEVT/IO truncation errors were added.
  - `ChunkError::FailedToBuildTemplateCache` was removed.
- JSON indentation behavior changed:
  - `ParserSettings::indent(..)` is still used for XML, but JSON output is now always **compact** in the streaming renderer. If you need pretty JSON, reformat the returned value/string yourself.

### Added
- Streaming JSON renderer + new parsing architecture (PR #267).
- New intermediate representation (IR) for BinXML (PR #278).
- WEVT_TEMPLATE extraction + offline cache + rendering helpers (PR #274).
- `evtx_dump`: support reading EVTX from stdin (PR #271).
- Re-export `RecordId` from crate root (PR #272).
- Fix parsing when chunk header offsets are too large (PR #273).
- Web-based viewer (WASM) (PR #252).

### Fixed
- When `validate_checksums` is disabled, fix multiple infinite-loop cases on malformed EVTX files (PR #263, #264).

### Performance
- **IR tree** replaces the old token vector (`Vec<...>`) in the hot path, dramatically reducing allocations and improving cache locality.
- **Streaming renderers** write JSON/XML directly to a sink (no `serde_json::Value` construction on the default path).
- **Fast UTF-16 escaping** via the new `utf16-simd` crate + `sonic-rs` writer integration.
- **Chunk arena pooling** in the multithreaded path reduces per-chunk allocator churn.

### WEVT usage (offline template cache)
This is **optional** and requires building with the Cargo feature `wevt_templates`.

- Build a cache index (JSONL) + extracted blobs:
  - `evtx_dump extract-wevt-templates --input <provider.dll> --output-dir /tmp/wevt_cache --overwrite > /tmp/wevt_cache/index.jsonl`
- Use the cache when dumping EVTX (fallback only when embedded templates are missing/corrupt):
  - `evtx_dump --wevt-cache-index /tmp/wevt_cache/index.jsonl <log.evtx>`
- Library usage:
  - Load the index and attach it to `ParserSettings` via `ParserSettings::wevt_cache(Some(Arc::new(WevtCache::load(..)?)))`.

**Full Changelog**: [`v0.9.0...v0.10.0`](https://github.com/omerbenamram/evtx/compare/v0.9.0...v0.10.0)

## [0.9.0 - 2025-02-21]

### Added
- Migrated to rust edition 2024.


## [0.8.5 - 2025-02-21]

### Fixed
- #249 - Extra Whitespace in LogonProcessName Field


## [0.8.4 - 2024-04-04]

### Fixed
- (bugfix) Fix json output when a node with attributes has the same key several times. thanks @yardlogs


## [0.8.2 - 2024-04-04]

### Added
- Binaries for linux and mac are now PGO optimized (should yield 10-20% performance improvement).

### Changed
- Dependencies updated to their latest versions.

### Fixed
- (bugfix) Fix off-by-6 bug in assemble.rs by @dgmcdona in https://github.com/omerbenamram/evtx/pull/238

## [0.8.1 - 2023-02-17]

### Fixed

- https://github.com/omerbenamram/evtx/issues/232 - Support for size_t, thanks @alexkornitzer

## [0.8.0 - 2022-08-29]

## Added

- A new feature for `evtx-dump` which allows selective dumping of event ranges.
- Added builds for apple silicon macs via cross compilation.

### Changed

- Ignore invalid header flags - thanks @Oskar65536
- Don't panic when a date has an invalid value (Use 1061.1.1 if raw value is 0,
  return an error otherwise) #209
- Use `insta` for snapshot testing
- Convert `#text` to an array if multiple elements with the same name exist

### Fixed

- https://github.com/omerbenamram/evtx/issues/201
- https://github.com/omerbenamram/evtx/issues/209
- https://github.com/omerbenamram/evtx/issues/221

## [0.7.2 - 2021-04-01]

### Changed

- Fix flags to be proper bitmasks and add no-CRC flag (#188) - thanks @Robo210

## [0.7.1 - 2021-03-26]

### Changed

- `fast-alloc` is no longer on by default, to support static MUSL builds for
  `evtx-dump` to enable it, build with `--features fast-alloc`.
- static binaries are now published for linux! take `evtx-dump` with you
  everywhere :)
- CI was migrated to github actions from azure pipelines.

## [0.6.9 - 2021-01-30]

### Fixed

- Fixed some imports which mistakingly imported serde internals.

## [0.6.8 - 2020-10-01]

### Fixed

- Allow for arbitrarily large EVTX files to parse correctly. (#128)

## [0.6.7 - 2020-08-28]

### Added

- calculated_chunk_count field to EvtxParser
- impl Debug for EvtxParser

### Changed

- Use calculated chunk count rather than header chunk count to continue parsing
  past 4294901760 bytes of chunk data.
- Moved function/error chunk indexes to u64 instead of u16 to allow for chunk
  indexes larger than u16 MAX

## [0.6.6 - 2020-01-22]

### Fixed

Another tiny fix where the parser might loop for very specific samples -
@codekoala thanks for the patch!

## [0.6.5 - 2020-01-14]

10% Speedup by using LTO on release.

### Changed

- Enabled link-time-optimizations.

## [0.6.4 - 2020-01-14]

This release should make `evtx_dump` 3 times faster on windows machines! Also -
about 25% faster on linux machines.

_NOTE_: this does not affect library code using `evtx`, only the binary target
`evtx_dump`.

If you are using `evtx` as a library, you might benefit significantly from
adapting a custom allocator!

### Changed

- Added `jemalloc`/`rpmalloc`(windows) to take advantage of smarter allocation
  management.
- Use buffered writing on `evtx_dump`.
- Better utilization of cached strings.

## [0.6.3 - 2020-01-11]

This version should be 10-15% faster!

### Fixed

- When using separate json attributes, if the element's value is empty, remove
  the empty mapping. #71

## [0.6.2 - 2019-12-17]

### Fixed

- An edge case where huge files could cause the parser to get stuck.

## [0.6.1 - 2019-12-05]

### Fixed

- A regression with `--seperate-json-attributes` caused by improvements in 0.6.0
  to JSON parsing for non-standard xml documents.

## [0.6.0 - 2019-11-26]

### Added

- Support for `EntityRef` nodes.

### Changed

- Error reporting should be better with this version.

### Fixed

- A bug where parser was accepting NUL bytes as strings.
- Fixed a bug where UTF-16 strings would yield more bytes after UTF-8 conversion
  and would be rejected.
- Support an edge case when some data might be missing from `OpenStartElement`
  node.
- A bug where XML records having multiple nodes with the same name will be
  incorrectly converted to JSON, ex.

```
<HTTPResponseHeadersInfo>
    <Header>HTTP/1.1 200 OK</Header>
    <Header>Connection: keep-alive</Header>
    <Header>Date: Thu, 18 May 2017 11:37:58 GMT</Header>
    <Header>Content-Length: 813</Header>
    <Header>Content-Type: application/pkix-crl</Header>
    <Header>Last-Modified: Tue, 02 May 2017 22:24:24 GMT</Header>
    <Header>ETag: 0x8D491A9FD112A27</Header>
    <Header>Server: Windows-Azure-Blob/1.0 Microsoft-HTTPAPI/2.0</Header>
    <Header>x-ms-request-id: 477c132d-0001-0045-443b-c49ae1000000</Header>
    <Header>x-ms-version: 2009-09-19</Header>
    <Header>x-ms-lease-status: unlocked</Header>
    <Header>x-ms-blob-type: BlockBlob</Header>
</HTTPResponseHeadersInfo>
```

Will now be converted to:

```json
{
  "HTTPResponseHeadersInfo": {
    "Header": "x-ms-blob-type: BlockBlob",
    "Header_1": "HTTP/1.1 200 OK",
    "Header_10": "x-ms-version: 2009-09-19",
    "Header_11": "x-ms-lease-status: unlocked",
    "Header_2": "Connection: keep-alive",
    "Header_3": "Date: Thu, 18 May 2017 11:37:58 GMT",
    "Header_4": "Content-Length: 813",
    "Header_5": "Content-Type: application/pkix-crl",
    "Header_6": "Last-Modified: Tue, 02 May 2017 22:24:24 GMT",
    "Header_7": "ETag: 0x8D491A9FD112A27",
    "Header_8": "Server: Windows-Azure-Blob/1.0 Microsoft-HTTPAPI/2.0",
    "Header_9": "x-ms-request-id: 477c132d-0001-0045-443b-c49ae1000000"
  }
}
```

## [0.5.1 - 2019-10-30]

### Fixed

- A bug which causes a panic (bounds check) on some corrupted records.

## [0.5.0 - 2019-10-07]

### Added

- `EvtxParser::records_json_value()` to allow working with records with a
  `serde_json::Value`. See `test_into_json_value_records` for an example.
- `EvtxRecord::into_output`, allowing serializing a record using a user-defined
  `BinXmlOutput` type.

### Changed

- `SerializedEvtxRecord` is now generic over it's `data`, allowing a simplified
  `BinXmlOutput` trait.

## [0.4.2 - 2019-09-05]

### Added

- `--separate_json_attributes` to allow producing a flat JSON structure.

### Changed

- updated deps.

## [0.4.0 - 2019-06-01]

File output is now supported by `evtx_dump`

### Added

- `--output` to allow writing to files, `--no-confirm-overwrite` to allow binary
  to overwrite existing files.

### Changed

- Logs are now printed to stderr instead of stdout
- Failure exit code is now `1` instead of `-1`
- Some of the structs used in parsing evtx have been moved to
  [`winstructs`](https://github.com/omerbenamram/winstructs)

## [0.3.3] - 2019-05-23

### Fixed

- A sneaky dbg! print found it's way into the release, added
  `#![deny(clippy:dbg_macro)]` to ensure this won't happen again.

## [0.3.2] - 2019-05-20

### Changed

- `EvtxParser::from_read_seek` is now public.
- updated deps.

## [0.3.1] - 2019-05-19

Implemented Ansi codecs!

### Added

- `--ansi-codec` to control the codec that will be used to decode ansi encoded
  strings inside the document.

### Fixed

- Parser will now print nicer messages when passed non-evtx files.

## [0.3.0] - 2019-05-14

This is a minor release due to the removal of `failure`.

### Added

- `--backtraces` to control backtraces in errors
- `-v, -vv, -vv` to control trace output in `evtx_dump`.

### Changed

- All errors in the crate are all of a uniform `evtx::err::Error` type. Errors
  are implemented with `snafu`, and are std compatible. In addition, errors now
  all contain backtraces.

### Fixed

- Parser will now correctly parse files which refer to binxml fragments as sized
  values. (#33)

## [0.2.6] - 2019-05-09

### Fixed

- Parser is less strict with samples that contain multiple EOF markers (inside
  nested XML fragments)

## [0.2.5] - 2019-05-03

This version is the first .2 version to have python support!

### Added

- `IntoIterChunks` for owned iteration over the chunks.

## [0.2.4] - 2019-05-01

### Added

- `--no-indent` flag for xml and json
- `--dont-show-record-number` to avoid printing records number.
- `-o jsonl` for JSON lines output (same as
  `-o json --no-indent --dont-show-record-number`).

### Fixed

- Parser is less strict in dirty samples which contain some amount of corrupted
  binxml data, and will try to recover the record.

- Don't unwrap on empty binxmlname elements.

## [0.2.2] - 2019-04-29

### Added

- Performance improvements. Parser should be ~15% faster (thanks @ohadravid)
- `--validate-checksums` flag to optionally be strict about checksum checks for
  chunk headers.

### Fixed

- Fixed missing data when parsing `StringArray` nodes. (thanks @ohadravid)
- Samples containing empty chunks (thanks @ohadravid)

## [0.2.1] - 2019-04-21

### Changed

- More API is now public, for use by library authors who want access to lower
  level primitives and types.

## [0.2.0] - 2019-04-20

This release contains some minor breaking changes to the API.

### Added

- Added JSON output support! JSON support is powered by serde and is zero-copy!
  This means there isn't much performance difference between the XML output and
  the JSON output.

- The deserializer is now lazy (thanks @ohadravid !). This will allow to perform
  some filtering on records based on their metadata before serializing them to
  save time.

### Changed

- Changed parallel iteration to rely only on `ParserSettings`, so
  `.parallel_records` has been removed.
- `EvtxParser` now needs to be mutable when deserializing records.
- When outputting target as XML, inner xml strings will be escaped, when using
  JSON, they will not be escaped.

### Fixed

- Parser will now coerce values of booleans which are not zero or one to true.

## [0.1.9] - 2019-04-19

### Added

- Now supporting `SystemTime`, floating types, and all numerical array types.

### Fixed

- strip nuls from ascii strings as well.

### Changed

- Now using `quick-xml`, which microbenchmarks show that is about 15-20% faster
  than `xml-rs`.

## [0.1.8] - 2019-04-18

### Fixed

- Removed trailing nul terminators from all strings.

### Changed

- Changed hex formatting padding.
- Changed binary output formatting to hexdump.

## [0.1.7] - 2019-04-18

### Fixed

- Range error when reading last chunk (#2)

### Changed

- Parser will now try to read more records even when surpassing the declared
  chunk number.

## [0.1.6] - 2019-04-13

### Fixed

- Fixed missing xml close tag (#1)

### Changed

- Removed `.unwrap()` from xml parsing code.

## [0.1.5] - 2019-04-02

### Added

- renamed associated binary to `evtx_dump`

### Fixed

- changed `assert_eq` to `debug_assert_eq`, to ensure the library won't crash in
  FFI.

## [0.1.4] - 2019-04-01

### Fixed

- A regression introduced from [#6](https://github.com/omerbenamram/evtx/pull/6)
  for files with a single chunk.

## [0.1.3] - 2019-04-01

### Changed

- Removed some uses on `.unwrap()` inside the records iterator, to communicate
  errors better.

### Fixed

- A bug with files that have only a single chunk failing at the end.

## [0.1.2] - 2019-03-31

### Added

- Multithreading support via rayon

### Changed

- Removed unsafe memory mapping code, use generics instead.

### Fixed

## [0.1.1] - 2019-03-30

### Added

### Changed

- Fixed a bug with chunk iteration

### Fixed

- Fixed a bug with chunk iteration

## [0.1.0] - 2019-03-30

Initial Release
