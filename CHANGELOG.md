# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `ParserSettings::recover_records(true)`, `Rebuild::recover_records(true)` and
  `evtx_dump --recover-records` also look for records in a full EVTX chunk whose header
  signature is damaged. They still report the chunk error. For example, overwriting
  only the second chunk header of `security.evtx` leaves 86 records recoverable.
  The rebuild counts them in `sources.slack`. With `--validate-checksums` these chunks
  remain skipped.

- `evtx_dump --overwrite` replaces the file named by `-f` without prompting. The original
  `--no-confirm-overwrite` spelling still works.
- `EvtxParser::from_file` loads a log from a `File` that is already open, as
  `EvtxParser::from_read_seek` does, and lets its worker threads read the file (see Changed).
  It reads the file header at the file's position but every chunk at its offset from the start
  of the file, so pass a file that is positioned at its start.
- With default features disabled, the library can read and write `.wevtcache` files,
  parse WEVT manifests, render templates and use `WevtCache` in the parser and carver.
  Enable `wevt_templates` for PE extraction and provider messages. Only `evtx_dump`
  needs `glob` for command-line patterns.
- `evtx_dump --carve` and `CarvedEvtx` put together a chunk that is split across fragments of
  its file, raw or NTFS-compressed, when the join is proven. Before, such a chunk kept only its
  records up to the break, and the rest came out, if at all, as lone records without their
  chunk. The rest of a cut chunk is looked for anywhere in the source: by the record ID and
  place of the record after the break (among the lone records for a raw chunk, among the
  compression units that start at a 512-byte sector for a compressed one, with the break
  between units or inside one), or before the next chunk of the log. A chunk put together is
  kept only when its events CRC32 matches, or, for a chunk flagged as having no CRC32, when
  its records follow each other to its free space with record IDs one apart; a chunk whose
  CRC32 is stale is not put together. It is kept up to its free space, without its slack, and
  its cut copies and the lone records that it holds are dropped, so its records come out once.
  A copy of a chunk cut short in its records is now dropped too when the chunk is found whole
  elsewhere in the source, before or after the copy. The bytes up to the cut and every
  whole record beyond it must match. A record with an out-of-sequence ID can break the
  chain without making the rest of the chunk unreadable.
  `CarvedEvtx::chunk_origins()` and `CarvedEvtx::chunk_origin(n)` give the extents of each
  chunk, where its bytes are in the source: one range for a chunk in one place, more for one put together. `evtx_dump --carve`
  prints how many on stderr, and `-v` where. On test NTFS volumes that hold 28 sample logs compressed and
  fragmented, a carve with 512-byte clusters missed 1,660 of 100,025 records before and 1
  after (35 chunks put together), and one with 1 KiB clusters 327 before and 1 after; the
  record still missed was missed before as well.
  The search uses what the decoding budget leaves and a few dozen joins for each cut chunk, so
  a carve still takes time linear in the source. A warning gives the number of cut chunks
  whose search reached its byte or attempt limit. On 32-bit targets, damaged record sizes
  and template offsets cannot wrap around into the chunk. A raw chunk is put together from the lone
  record after each break, so only with lone records on, or, when the break cuts its last
  record, from the next chunk of the log, which needs no lone records.
- `evtx_dump rebuild` writes the records of EVTX files and carves back out as `.evtx` files,
  a set of files for each log, with a report: `evtx_dump rebuild [INPUT]... [--carve
  SOURCE]... -o DIR [--json] [--overwrite]`. Each positional `INPUT` is an EVTX file.
  If the file header is damaged, the rebuild reads the chunks at their fixed offsets
  and notes the damage in the report. Each `--carve SOURCE` scans raw data for logs
  in a disk image or a damaged file, just like `evtx_dump --carve`. Each record
  renders as `evtx_dump` would print it from the input. The report counts records left
  out when this is impossible. A log is the records of one computer and
  channel, as the parser renders their `Computer` and `Channel`
  (`Security_WIN-03DLIIOFRRA.evtx`; a `/` in a channel name becomes `%4`, as Windows names its
  own files). When record IDs of one log repeat with other contents, as after the log was
  cleared or the computer set up again, each run of IDs is a file of its own, numbered by
  time: the first keeps the log's name, and later ones get `_gen2`, `_gen3` and on. A
  generation none of whose records can be written has no file and no number, and the report
  counts it. A copy of a record (same log, ID and time, rendering the same, as a 64-bit hash
  of the rendering under a key chosen for each run says) is written once, from the most
  certain place it was found, across all inputs. A lone record missing template definitions
  can also match a record in a complete chunk by its exact original bytes. All matching
  chunks must agree on the log, rendering and every template, including nested definitions
  and any the carve recovered. A matching record that fails to parse or render leaves
  the lone record separate. This comparison covers records without a known chunk and
  with at most 16 template instances. Above 16,384 such records or 8 MiB of them the rebuild
  uses only the usual rendered comparison. Records with the same ID and other contents
  are all kept. Which copy is kept, which generation each record goes on, and so every byte
  written, depend only on the inputs and options: two runs write the same files. When two
  logs would have the same file name, the second gets `~2` once, before `_gen` and `_part`, in
  all its files. Records whose `System` does not name both as text go to `unknown-log.evtx`,
  and so do the records of a log first seen after 4,096 others (`evtx::rebuild::MAX_LOGS`),
  which the report counts as `past_log_limit`.
  Each file is a complete log with its file header, chunk headers, string and template tables
  and CRC32s, and its records keep their record IDs, in order; its chunks are new, so the
  records of a file can come from many chunks and inputs. `rebuild-report.json` in `DIR` is
  the library's `RebuildReport` as JSON. Under `logs`, for each log its name, `generations`,
  the generations not written, `past_log_limit`, and its `files`: for each file its
  `file_name`, generation and part (numbered from 1), records, chunks, first and last record
  ID and time, each run of missing IDs (`first_id`, `last_id`, `count`, and the records on
  either side, whose timestamps are what those records say, not bounds on when the missing
  ones were written), how many records came from whole chunks, NTFS-compressed chunks, chunk
  slack and records outside every chunk (`sources`), how many were found only in EVTX inputs,
  only in carves, or in both (`found_in`), and how many came from each input. Under `inputs`,
  for each input its label (its path), `kind` (`evtx` or `carve`), the error if it could not
  be read at all (with each error under it), and its records: `records` = `written` +
  `duplicates` + `losses`, with the losses by reason (unreadable, not rewritten, too large,
  over the file limit, and the lone records that the carve left out, also those of a chunk
  that can't be parsed). An EVTX input also has `damaged_file_header`. A carve also has
  `unreadable_bytes`, the number of unreadable source bytes. The rebuild counts a record
  as lost if its ID or time changes on the second read or the carve leaves it out.
  Then `records_lost`, `incomplete`, and `error` when the rebuild stopped.
  `--json` also writes the same report to stdout, including the error report if the
  rebuild fails before it can save one. The summary on stderr lists only nonzero losses
  and warns about other `.evtx` files in `DIR`. A completed run exits with 3 if an input
  could not be read or records, chunks or source bytes were lost. Missing IDs alone do
  not change the exit status. An input that can't be read does not stop the others. Neither does
  an input that is not an EVTX file (a damaged header and no chunk after it), or a `--carve`
  source that can't be opened or carved: each is reported with its error.
  `rebuild` stops without prompting if a log or report would replace an existing file.
  `--overwrite` lets it replace those files. Other files in the directory stay untouched.
  With `-v`, the command warns about unreadable inputs and damaged file headers as it
  reads the inputs. Slack recovery is off by default. The command takes `--recover-records`,
  `--validate-checksums`, `--threads`, `--ansi-codec`, `-v`, and
  `--wevt-cache` with `--carve`. `--validate-checksums` skips the chunks of EVTX inputs and
  carves whose CRC32s do not match, but not the chunks that a carve writes for lone records,
  whose CRC32s are the carve's own; `evtx_dump --carve --validate-checksums` does the same.
  Each file is written and synced under a temporary name ending in `.partial` in `DIR`.
  Its final name appears only once the file is complete. A new output never replaces a
  file that appeared during the write. When replacing an existing file, the rebuild checks
  its identity again before renaming. It never replaces a symbolic link, special file,
  input, carve source or WEVT cache. A run that stops on an error leaves no file that
  passes for a log, and still writes the report, with the error and the files completed; a
  run into a directory whose report may not be replaced fails before it reads anything. It
  reads each input twice and keeps an index of 48 bytes for each record and up to 512 chunks of
  the inputs, not the records: rebuilding 100,107 records carved from a 2 GiB image took
  about 1.6 s and 57 MiB here. All inputs are read through one parsing pipeline: rebuilding
  3,000 small EVTX files takes about 85 ms, where reading them one after the other took about
  450 ms.
  In the library, this is the new `evtx::rebuild` module. `Rebuild::new()` takes EVTX inputs
  with `.evtx()`: `EvtxInput::from_path(path)`, `EvtxInput::from_reader(label, reader)`, or
  `EvtxInput::open_with(label, closure)`, which opens the input only while it is read, at most
  64 at once. `CarveInput::from_path(path)` runs a full scan and protects the source from
  replacement. Pass an existing carve with `CarveInput::new(label, &mut carved)` or use
  `CarveInput::from_fn(label, closure)`, which carves when the input is read and reports an
  error as the input's. A bare reader is not an input: each input has a label, which the
  report and errors name. The options are setters on `Rebuild` (`recover_records`,
  `validate_checksums`, `threads` and `ansi_codec`). The rendering that tells copies apart
  is fixed. `.write_to(&OutputDir)` writes the logs and `rebuild-report.json`.
  The default policy is `OnExisting::Fail`. Use `OnExisting::Replace` to replace readable
  regular files whose identity can be checked, and `OutputDir::protect` for extra inputs.
  To include the result in your own JSON, call `OutputDir::prepare_report` before scanning,
  `.write_logs_to(&OutputDir)` for the logs and `PendingReport::write_json` at the end.
  Disk output is available on native targets.
  `.write_to_memory()` also works on WebAssembly and returns the files as
  `MemoryFile { file_name, bytes }` with the report. All three return a `RebuildReport`, or a
  `RebuildError` with its `kind` (`RebuildErrorKind`), the report of what was done, and, from
  `write_to_memory`, the files that are complete (`files`). `RebuildReport` sums its inputs
  with `records_lost()`, `duplicates()`, `unreadable_chunks()`, `unreadable_bytes()` and
  `inputs_not_read()`. `InputReport::kind` is an `InputKind`: `Evtx { damaged_file_header }`
  or `Carve { unreadable_bytes }`. A `MissingRange` has the fields
  `first_id`, `last_id`, `count`, `previous` and `next`, and `ids()`. A `RebuiltLog` has
  `name` and `generations`. With no inputs, a rebuild writes no logs and an empty report.

- `evtx_dump --carve` (and `evtx::carve::CarvedEvtx`) also finds the chunks of logs that NTFS
  compressed, as Windows often keeps `winevt\Logs`. Such a log is on disk as LZNT1 data, in
  which a raw scan finds no chunks. Each chunk is decoded with the cluster size of its volume
  (512 bytes to 4 KiB, found by trying each until the chunk's CRC32 matches), and is then
  carved, deduplicated and parsed like any other, with `--recover-records` too. Raw carving is
  as fast as before. `evtx_dump --carve -v` says which chunks were compressed, and
  `CarvedEvtx::chunk_origins()` says where each chunk of the virtual file came from:
  `ChunkOrigin::Carved` with a `CarvedChunk` (its offset, its extents, and for a compressed
  chunk an `NtfsCompression` with how many compressed bytes it took and the cluster size), or
  `ChunkOrigin::LoneRecords`. Unlike `chunk_offsets()`, it also lists the chunks of lone
  records. A chunk whose records end in the first compression unit of
  more than one cluster size keeps only what those decode the same (its first 4, 12 or 28 KiB),
  and its cluster size is `None`: nothing shows which is right. When the bytes before a raw
  chunk look like the start of compressed data, the chunk whose CRC32 matches is kept, then the
  one with more whole records (a record is whole only with a time stamp that reads, among other
  checks), then the chunk as it is if it has records that hold up past its first 4 KiB, and else
  the decoded one. What chunks decode to is limited to 64 MiB plus 32 bytes for each byte of the
  source, so that a crafted source can't make a carve take more than linear time; a volume of
  compressed logs uses about 2 bytes for each of its own.
  `scripts/make_ntfs_compressed_fixture.sh` builds the test data on an NTFS volume made with
  `mkntfs` and `ntfs-3g`.
- `evtx_dump --carve` and `CarvedEvtx` now also find records outside every carved chunk, such
  as the records of a chunk whose header was overwritten. Before, they were skipped. Each one
  is checked (its size and the copy of it at its end, a time between 1990 and 2100, and a body
  that parses as one template instance), and an exact copy of a record found already, inside a
  carved chunk or not, is dropped. Its template is taken from the record itself, from
  elsewhere in its lost chunk (read from the image, with each name checked against its hash),
  from a carved chunk or another such record, or from `--wevt-cache`, in that order. A record
  whose template is found nowhere still comes out, with its ID and time, under a synthetic
  template: `<Event><UnknownTemplate TemplateId="0x…"><Value0 Type="…">…</Value0>…`, one
  element for each value, with the value's type. The records are written into new chunks that
  the virtual file holds after the carved ones, so they come out after the records of the last
  carved chunk, in every output format. When the oldest carved chunk (the one with the lowest
  record ID, where the parser starts) is not the first one found, the records of the carved
  chunks before it come out after the lone records. Records of a carved chunk past a byte of
  it that can't be read, up to its free space, are found the same way, and use that chunk's
  templates; its slack past that byte is not searched. A record with a byte in it that can't
  be read is not taken. Neither the records nor their chunks are held in memory: a chunk is
  written from the source when the parser reads it. What is held is a few hundred bytes for
  each record, its templates, and each chunk's 512-byte header.
- `CarveOptions` and `CarvedEvtx::with_options` choose what the scan looks for (`scan`:
  `Scan::ChunksOnly`, `Scan::LoneRecords`, or `Scan::LoneRecordsAndManifests`, the default)
  and lend a WEVT cache to find templates in (`wevt_cache(Arc<WevtCache>)`).
  Template lookup uses a random hash key and checks the contents of each possible copy.
  `CarvedEvtx::lone_records()` lists the records found, as
  `LoneRecord`s: offset, size, record ID, time, the chunk of the virtual file that holds it
  (`chunk`, `None` when it was too large for one), and for its template and each nested
  template a `LoneTemplate`: `Defined` with the `DefinitionSite` where its definition was read
  (in the record, in another lone record of its lost chunk, or in a carved chunk), `Matched`
  with the `TemplateOrigin` of a template from elsewhere (a carved chunk, another lone record,
  the WEVT cache or a manifest) and how it was matched (`MatchedBy::Guid` or
  `MatchedBy::IdAndValueTypes`), or `Synthetic` for one built from the values.
  `LoneRecord::has_synthetic_template` says whether any of its templates is synthetic.
  `CarvedEvtx::lone_record_losses()` counts, by reason, the records found that the virtual file
  does not give: too large for a chunk, unreadable or changed when read again from the source,
  or with BinXML that could not be read. A BinXML value whose tokens can't be read counts as
  BinXML that can't be read: its bytes name things by where they were in the record's lost
  chunk, so written as they are into a new chunk they could render as something else.
  The count includes losses both when planning the chunks and when writing them, once
  per record. It is complete once the virtual file has been read.
- `evtx_dump --carve` prints `Found N records outside the carved chunks` on standard error
  when it writes any, and how many of them have a template that was not found. With `-v` it
  prints one line for each, with its offset and the origin of its templates.
  `--wevt-cache` is used to find their templates too.
- `EvtxChunkHeader` derives `Clone`, and `ChunkFlags` derives `Clone`, `Copy`, `PartialEq` and
  `Eq`.
- `evtx_dump --carve` and `CarvedEvtx` also find the template manifests that the source holds
  (the `WEVT_TEMPLATE` resource, which starts with `CRIM`, of each event provider's DLL or
  EXE), and take the templates of records outside the carved chunks from them, after
  `--wevt-cache`, by template GUID or by template ID and value types. A disk image with event
  logs on it usually holds those binaries, so such records get their names with nothing to
  supply: in a test image of a Security chunk without its first 4 KiB and the binaries of
  `samples/dlls`, the event data of 69 of 72 records comes out named, where before it came out
  as `Value0`, `Value1` and so on. A `CRIM` magic counts only when its header holds up, and a
  manifest is read leniently: one cut short or damaged gives the templates that are still
  whole. Each such magic is read, also one inside a manifest found before it, so that a
  crafted or damaged header does not hide the manifests after it; the steps a manifest takes
  are bounded by its bytes, and those of a block of the scan by the block's, with a warning
  when they run out. A template is listed only when the source holds all of it and its BinXML
  ends with its root element closed and the end-of-stream token, so that a template cut short
  or zeroed at its end is not taken for one with fewer elements, and copies of a template that
  do not read do not keep out one that does; templates from `--wevt-cache` for lone records
  are checked the same way. Only the bytes outside carved chunks are searched, and
  a binary that NTFS or WOF compressed is not decoded. Each manifest is listed while its block
  of the source is in memory, on the thread that searches it for lone records; one that runs
  past its block is read again after the scan. Each template is read during the scan to check
  it, and again from the source when a record needs it. `TemplateOrigin::Manifest` says that a
  template came from one, `CarvedEvtx::template_manifests()` lists those that list templates
  (`CarvedManifest`: `offset`, the `size` that its header declares, and `template_count`), and
  `CarveOptions::new().scan(Scan::LoneRecords)` turns the search off. `evtx_dump --carve`
  prints `Found N template manifests (M templates) of event providers in …` when it finds any, and with `-v` a line for each. On a 517 MiB image with
  2,000 manifests, 20 logs and 583 lone records, `--carve` takes 20 to 25% more CPU time than
  without the search (about 296 against 248 ms), and 4 to 18% more wall time, the more the
  busier the machine; on a 2 GiB image without manifests, the same wall time within noise and
  10 to 15% more CPU time.
- A lone record's template is looked for among up to 4 templates with its GUID from each kind
  of source, tried in this order: carved chunks, other lone records, the WEVT cache, manifests.
  Templates of one kind that can't be read do not keep out those of the next. Carved chunks
  now come before other lone records, as documented: a carved chunk's definition is whole and
  checked, while a lost chunk's is read from where a lone record says the chunk started.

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

- The chunks that `evtx_dump --carve` builds for records outside every chunk now also fill the
  chunk's template table, pad each record to a multiple of 8 bytes, and leave the last 8 bytes of
  the chunk free, as Windows does. The records they hold do not change. libevtx read some of the
  records at the end of such a chunk as damaged before.

- `evtx_dump --carve` (and `CarvedEvtx`) takes two chunks to be copies when their header and
  records, up to the free space offset, are the same, whatever is in their slack after that.
  It took them to be copies only when all 64 KiB were the same. Of two copies, the one of which
  the source holds more is now kept, at the place of the first one found: a copy cut short in
  its slack, by the end of the source or by the next chunk, gives way to a whole one. A copy cut
  short in its records is still a chunk of its own. So a chunk that is in the source twice with
  different slack is now carved once, with the slack of the copy found first.
- `evtx_dump --carve` fails only when it finds no chunks and no records. Its message is now
  `No EVTX chunks or records were found in …`. A record outside the carved chunks that is too
  large to write with its templates is left out, said so on standard error, and counted as a
  record that could not be read: the exit status is 3. So is one that could not be read again
  from the input when its chunk was written, which it says after the output.
- After a record of a chunk that can't be read, the parser looks for the next record by its
  ID in the range the chunk header names. When that range is reversed (its first ID is after
  its last), it now takes any ID, where before it found no more records in the chunk.
- In a chunk whose header names a reversed ID range, the parser no longer ends its walk after
  the first record whose ID is the header's last ID: it reads records on up to the chunk's
  free space. Before, the records after that one were read only as stale records, with
  `recover_records`.
- The virtual file of `CarvedEvtx` has the chunks that hold these records after the
  carved chunks, and its `len()` and the chunk count in its file header count them. Such a
  chunk's header names an ID range whose first ID is above its last, so that the parser never
  starts the log at it.

### Fixed

- Rebuild gives one warning per affected input with the number of records left out
  by the generation or file limit. Its report still counts every lost record.
- Rebuild counts chunks from the fixed 4,096-byte header boundary even if the header
  gives the wrong size, and marks that header as damaged. It also reports a final
  chunk cut off in its header if the complete `ElfChnk` signature is present.
  A cut in free space after all the records still counts as a complete read.
- Rebuild closes a file it opened as soon as a seek or length query fails. A batch
  of unreadable files can no longer keep those handles open until the rebuild ends.
  On the second read it closes the oldest reader before opening another, keeping
  at most 64 inputs opened from paths or callbacks open at once.
- `evtx_dump` rejects inputs and options before `rebuild` instead of silently ignoring
  them. The command exits with status 2 before creating the output directory.
- A fatal error now marks both `RebuildError::report` and the saved `rebuild-report.json`
  as incomplete even when the rebuild stopped before it could count any losses.
  `RebuildReport::error` includes the cause, even for a rebuild into memory or a failure
  to write the report. The command still exits with 1.
- `Rebuild::new()` and `Rebuild::default()` now use the same automatic parallelism as
  `.threads(0)`. `EvtxParser` still defaults to one thread. Explicitly setting
  `.num_threads(0)` selects automatic parallelism while iterating.
- Inside Rayon, `EvtxParser`, `CarvedEvtx` and `Rebuild` now parse chunks on the
  calling worker. Concurrent readers can finish even when they occupy every worker
  in the pool. The `multithreading` feature now requires Rayon 1.7 or later.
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
