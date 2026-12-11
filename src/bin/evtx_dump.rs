#![allow(clippy::upper_case_acronyms)]

use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, ArgMatches, Command};
use dialoguer::Confirm;
use indoc::indoc;

use evtx::carve::{CarveOptions, CarvedEvtx, ChunkOrigin};
use evtx::err::EvtxError;
use evtx::rebuild::{ExistingFiles, OutputDir, Rebuild, RebuildOptions};
use evtx::{AnsiCodec, EvtxParser, ParserSettings, RenderedChunk, RenderedChunkItem};
use log::Level;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tempfile::tempfile;

#[path = "evtx_dump/apply_wevt_cache.rs"]
mod apply_wevt_cache;
#[path = "evtx_dump/dump_template_instances.rs"]
mod dump_template_instances;
#[path = "evtx_dump/extract_wevt_templates.rs"]
mod extract_wevt_templates;
#[path = "evtx_dump/info.rs"]
mod info;

#[cfg(all(not(target_env = "msvc"), feature = "fast-alloc"))]
use tikv_jemallocator::Jemalloc;

#[cfg(all(not(target_env = "msvc"), feature = "fast-alloc"))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

#[cfg(all(target_env = "msvc", feature = "fast-alloc"))]
#[global_allocator]
static ALLOC: rpmalloc::RpMalloc = rpmalloc::RpMalloc;

// rpmalloc calls advapi32's OpenProcessToken, LookupPrivilegeValueA and AdjustTokenPrivileges, to
// use large pages, without linking advapi32. The windows-sys 0.59 import library that other
// dependencies used to bring in happened to provide them.
#[cfg(all(target_env = "msvc", feature = "fast-alloc"))]
#[link(name = "advapi32")]
unsafe extern "system" {}

#[derive(Copy, Clone, PartialOrd, PartialEq, Eq)]
pub enum EvtxOutputFormat {
    JSON,
    XML,
}

struct EvtxDump {
    parser_settings: ParserSettings,
    input: PathBuf,
    show_record_number: bool,
    output_format: EvtxOutputFormat,
    /// Where the records go: stdout, until `open_output` has created the `-f` file.
    output: Box<dyn Write>,
    /// The `-f` file, until it has been created.
    output_file: Option<PathBuf>,
    verbosity_level: Option<Level>,
    stop_after_error: bool,
    /// When set, only the records whose event record IDs are in these ranges are output.
    ranges: Option<Ranges>,
    /// What could not be read, and so is missing from the output.
    missing: Incomplete,
    /// Whether the input is raw data to carve chunks from, rather than an EVTX file.
    carve: bool,
    /// The `--wevt-cache`, which carving also finds lone records' templates in.
    wevt_cache: Option<std::sync::Arc<evtx::wevt_templates::WevtCache>>,
    /// `--rebuild`: where to write the logs instead of printing the records, and how.
    rebuild: Option<RebuildTarget>,
}

/// What `--rebuild` writes into, and which records it takes.
struct RebuildTarget {
    dir: OutputDir,
    options: RebuildOptions,
}

impl EvtxDump {
    pub fn from_cli_matches(matches: &ArgMatches) -> Result<Self> {
        let input = PathBuf::from(
            matches
                .get_one::<String>("INPUT")
                .expect("This is a required argument"),
        );

        let output_format = match matches
            .get_one::<String>("output-format")
            .expect("has default")
            .as_str()
        {
            "xml" => EvtxOutputFormat::XML,
            "json" | "jsonl" => EvtxOutputFormat::JSON,
            _ => EvtxOutputFormat::XML,
        };

        let no_indent = flag_or_jsonl(matches, "no-indent");

        let separate_json_attrib_flag = matches.get_flag("separate-json-attributes");

        let no_show_record_number = flag_or_jsonl(matches, "no-show-record-number");

        let num_threads: u32 = *matches.get_one("num-threads").expect("has default");

        let num_threads = match (cfg!(feature = "multithreading"), num_threads) {
            (true, number) => number,
            // The default (0) and `-t 1` ask for nothing a build without threads lacks.
            (false, 0 | 1) => 1,
            (false, _) => {
                eprintln!(
                    "turned on threads, but library was compiled without `multithreading` feature! using fallback sync iterator"
                );
                1
            }
        };

        let validate_checksums = matches.get_flag("validate-checksums");
        let stop_after_error = matches.get_flag("stop-after-one-error");

        let event_ranges = matches.get_one::<Ranges>("event-ranges").cloned();

        let verbosity_level = match matches.get_count("verbose") {
            0 => None,
            1 => Some(Level::Info),
            2 => Some(Level::Debug),
            3 => Some(Level::Trace),
            _ => {
                eprintln!("using more than  -vvv does not affect verbosity level");
                Some(Level::Trace)
            }
        };

        let ansi_codec = *matches
            .get_one::<AnsiCodec>("ansi-codec")
            .expect("has default");

        let wevt_cache_path = matches.get_one::<String>("wevt-cache").map(Path::new);
        let mta_path = matches.get_one::<PathBuf>("mta").map(PathBuf::as_path);
        let messages_paths = matches.get_many::<PathBuf>("messages");

        // What can be checked about the output file is checked (and asked) now, before any
        // long work. The file itself is created once the input has been opened (see
        // `open_output`).
        let output_file = matches
            .get_one::<String>("output-target")
            .map(PathBuf::from);
        if let Some(output_file) = &output_file {
            let read = (!Self::is_stdin_input(&input)).then_some(input.as_path());
            Self::check_output_file(
                output_file,
                !matches.get_flag("no-confirm-overwrite"),
                read.into_iter()
                    .chain(wevt_cache_path)
                    .chain(mta_path)
                    .chain(
                        messages_paths
                            .clone()
                            .into_iter()
                            .flatten()
                            .map(PathBuf::as_path),
                    ),
            )?;
        }

        let wevt_cache = wevt_cache_path
            .map(|path| evtx::wevt_templates::WevtCache::load(path).map(std::sync::Arc::new))
            .transpose()?;

        let mta = mta_path
            .map(|path| evtx::mta::MtaFile::from_path(path).map(std::sync::Arc::new))
            .transpose()?;

        let messages = messages_paths
            .map(|paths| -> Result<_> {
                let locale = matches
                    .get_one::<String>("messages-locale")
                    .map(String::as_str);
                let mut catalog = evtx::wevt_templates::messages::MessageCatalog::new();
                for path in paths {
                    catalog.add_path(path, locale).with_context(|| {
                        format!("failed to read messages from `{}`", path.display())
                    })?;
                }
                if catalog.provider_count() == 0 {
                    eprintln!("warning: found no event providers in the --messages paths");
                }
                Ok(std::sync::Arc::new(catalog))
            })
            .transpose()?;

        let carve = matches.get_flag("carve");
        let recover_records = matches.get_flag("recover-records");
        let rebuild = matches
            .get_one::<PathBuf>("rebuild")
            .map(|dir| -> Result<_> {
                let prompt = !matches.get_flag("no-confirm-overwrite");
                let existing = Self::check_rebuild_dir(dir, prompt)?;
                // Neither the input nor the template cache is replaced by a file written.
                let read = (!Self::is_stdin_input(&input)).then_some(input.as_path());
                let dir = read
                    .into_iter()
                    .chain(wevt_cache_path)
                    .fold(OutputDir::new(dir).existing_files(existing), |dir, path| {
                        dir.protect(path)
                    });
                let options = RebuildOptions::new()
                    .threads(num_threads.try_into().expect("u32 -> usize"))
                    .validate_checksums(validate_checksums)
                    .recover_records(recover_records)
                    .ansi_codec(ansi_codec);
                Ok(RebuildTarget { dir, options })
            })
            .transpose()?;
        if mta.is_some() && (carve || recover_records) {
            eprintln!(
                "warning: a carved or recovered record may get another event's message unless \
                 the .MTA file is this log's own (see --help)"
            );
        }

        let parser_settings = ParserSettings::new()
            .num_threads(num_threads.try_into().expect("u32 -> usize"))
            .validate_checksums(validate_checksums)
            .separate_json_attributes(separate_json_attrib_flag)
            .indent(!no_indent)
            .ansi_codec(ansi_codec)
            .recover_records(recover_records)
            .wevt_cache(wevt_cache.clone())
            .mta(mta)
            .messages(messages);

        Ok(EvtxDump {
            parser_settings,
            input,
            show_record_number: !no_show_record_number,
            output_format,
            output: Box::new(BufWriter::new(io::stdout())),
            output_file,
            verbosity_level,
            stop_after_error,
            ranges: event_ranges,
            missing: Incomplete::default(),
            carve,
            wevt_cache,
            rebuild,
        })
    }

    /// Main entry point for `EvtxDump`
    pub fn run(&mut self) -> Result<()> {
        if let Err(err) = self.try_to_initialize_logging() {
            eprintln!("{:?}", err);
        }

        let input = self.open_input()?;
        if self.carve {
            let options = match &self.wevt_cache {
                Some(cache) => CarveOptions::new().wevt_cache(cache),
                None => CarveOptions::new(),
            };
            let mut carved = CarvedEvtx::with_options(input, options)
                .with_context(|| format!("Failed to carve chunks from {}", self.input.display()))?;
            self.describe_carve(&carved)?;
            if let Some(target) = self.rebuild.take() {
                self.rebuild(&target, Rebuild::from_carve(&mut carved))?;
                return self.finish();
            }
            let parser = EvtxParser::from_read_seek(&mut carved).with_context(|| {
                format!(
                    "Failed to read the chunks carved from {}",
                    self.input.display()
                )
            })?;
            self.dump(parser)?;
            // Known once their chunks have been read.
            let losses = carved.lone_record_losses();
            let left_out = losses.total() - losses.too_large;
            if left_out > 0 {
                eprintln!(
                    "Left out {left_out} records outside the carved chunks: {} could not be read \
                     again from {}, {} changed there since the scan, and {} have BinXML that \
                     could not be read to be written into a chunk (see the warnings above)",
                    losses.unreadable,
                    self.input.display(),
                    losses.changed,
                    losses.unparsable,
                );
            }
            self.missing.records += losses.total();
            self.missing.unread_bytes = carved.unreadable_bytes();
            return self.finish();
        }
        if let Some(target) = self.rebuild.take() {
            self.rebuild(&target, Rebuild::from_evtx(input))?;
            return self.finish();
        }
        let parser = if Self::is_stdin_input(&self.input) {
            EvtxParser::from_read_seek(input).context("Failed to parse EVTX data from stdin")
        } else {
            EvtxParser::from_read_seek(input)
                .with_context(|| format!("Failed to open evtx file at: {}", self.input.display()))
        }?;
        self.dump(parser)?;
        self.finish()
    }

    /// Prints what a carve found on stderr, and with `-v` where each chunk, manifest and lone
    /// record is. Fails when it found nothing.
    fn describe_carve<R: Read + Seek>(&self, carved: &CarvedEvtx<R>) -> Result<()> {
        let input = self.input.display();
        eprintln!(
            "Carved {} chunks from {input}",
            carved.chunk_offsets().len()
        );
        let origins =
            || (0..carved.chunk_count()).filter_map(|n| Some((n, carved.chunk_origin(n)?)));
        let reassembled = origins()
            .filter(|(_, origin)| match origin {
                ChunkOrigin::Raw { extents, .. } | ChunkOrigin::Lznt1 { extents, .. } => {
                    extents.len() > 1
                }
                _ => false,
            })
            .count();
        if reassembled > 0 {
            eprintln!(
                "Put together {reassembled} chunks from pieces of the input: their file is \
                 fragmented where they are (see -v for where the pieces are)"
            );
        }
        let manifests = carved.template_manifests();
        if !manifests.is_empty() {
            let templates: usize = manifests
                .iter()
                .map(|manifest| manifest.listed_template_count)
                .sum();
            eprintln!(
                "Found {} template manifests of event providers in {input}, which list \
                 {templates} templates",
                manifests.len(),
            );
        }
        let lone = carved.lone_records();
        let planned: Vec<_> = lone
            .iter()
            .filter(|record| record.planned_chunk.is_some())
            .collect();
        if !planned.is_empty() {
            let synthetic = planned
                .iter()
                .filter(|record| record.has_synthetic_template())
                .count();
            eprintln!(
                "Found {} records outside the carved chunks{}",
                planned.len(),
                match synthetic {
                    0 => String::new(),
                    n => format!(
                        "; {n} of them have a template that was not found, and come out \
                         with their values without names"
                    ),
                }
            );
        }
        let too_large = carved.lone_record_losses().too_large;
        if too_large > 0 {
            eprintln!(
                "Left out {too_large} records outside the carved chunks: they are too large \
                 to write with their templates (see -v for where they are)"
            );
        }
        if carved.unreadable_bytes() > 0 {
            eprintln!(
                "{} bytes of {input} could not be read and were skipped",
                carved.unreadable_bytes(),
            );
        }
        // Not an empty log: nothing here to dump, which a script should hear about.
        if carved.chunk_offsets().is_empty() && lone.is_empty() {
            bail!("No EVTX chunks or records were found in {input}");
        }
        let pieces = |extents: &[std::ops::Range<u64>]| {
            if extents.len() > 1 {
                let pieces: Vec<String> = extents
                    .iter()
                    .map(|piece| {
                        format!(
                            "{}..{} ({:#x}..{:#x})",
                            piece.start, piece.end, piece.start, piece.end
                        )
                    })
                    .collect();
                format!(
                    "; put together from {} pieces of the input: {}",
                    pieces.len(),
                    pieces.join(", ")
                )
            } else {
                String::new()
            }
        };
        for (number, origin) in origins() {
            match origin {
                ChunkOrigin::Raw {
                    offset, extents, ..
                } => log::info!(
                    "chunk {number}: offset {offset} ({offset:#x}){}",
                    pieces(extents)
                ),
                ChunkOrigin::Lznt1 {
                    offset,
                    extents,
                    compressed_len,
                    cluster_size,
                    ..
                } => log::info!(
                    "chunk {number}: offset {offset} ({offset:#x}), NTFS-compressed: \
                     {compressed_len} bytes of LZNT1 data, {}{}",
                    cluster_size.map_or_else(
                        || "cluster size unknown, only what decodes the same with each".to_string(),
                        |size| format!("{size}-byte clusters")
                    ),
                    pieces(extents)
                ),
                _ => {}
            }
        }
        for manifest in manifests {
            let offset = manifest.offset;
            log::info!(
                "template manifest: offset {offset} ({offset:#x}), {} bytes declared, {} \
                 templates listed",
                manifest.declared_size,
                manifest.listed_template_count
            );
        }
        for record in lone {
            let offset = record.offset;
            let chunk = match record.planned_chunk {
                Some(chunk) => format!("chunk {chunk}"),
                None => "left out: too large with its template".to_string(),
            };
            let nested = record
                .nested_templates
                .iter()
                .map(|found| format!("; nested template {found}"))
                .collect::<String>();
            log::info!(
                "lone record {}: offset {offset} ({offset:#x}), {chunk}, template {}{nested}",
                record.event_record_id,
                record.template
            );
        }
        Ok(())
    }

    /// Refuse a `--rebuild` directory that this run can't or mustn't write into, without
    /// touching it. A directory that holds files already is written into only when the user
    /// agrees (or passed `--no-confirm-overwrite`): files there with the names of the files
    /// written are replaced.
    fn check_rebuild_dir(dir: &Path, prompt: bool) -> Result<ExistingFiles> {
        if dir.exists() && !dir.is_dir() {
            bail!(
                "--rebuild needs a directory, and {} is not one",
                dir.display()
            );
        }
        let has_files = dir.is_dir()
            && fs::read_dir(dir)
                .with_context(|| format!("Failed to read the directory {}", dir.display()))?
                .next()
                .is_some();
        if !has_files {
            return Ok(ExistingFiles::Refuse);
        }
        if prompt {
            confirm(format!(
                "{} is not empty: replace the files there that have the names of the rebuilt logs?",
                dir.display()
            ))?;
        }
        Ok(ExistingFiles::Replace)
    }

    /// Runs `rebuild` into the directory of `target`, writes its report there, and prints a
    /// summary of it.
    fn rebuild(&mut self, target: &RebuildTarget, rebuild: Rebuild<'_>) -> Result<()> {
        let dir = &target.dir;
        let report = match rebuild.options(target.options.clone()).write_to(dir) {
            Ok(report) => report,
            Err(failure) => {
                if !failure.completed.is_empty() {
                    eprintln!(
                        "Wrote {} whole files into {} before the rebuild stopped:",
                        failure.completed.len(),
                        dir.path().display()
                    );
                    for file in &failure.completed {
                        eprintln!("  {}", file.file_name);
                    }
                }
                return Err(anyhow::Error::new(failure).context(format!(
                    "Failed to rebuild the logs of {}",
                    self.input.display()
                )));
            }
        };
        let report_path = dir.write_report(&report).with_context(|| {
            format!(
                "Failed to write {}",
                dir.path().join(evtx::rebuild::REPORT_FILE_NAME).display()
            )
        })?;
        let logs: std::collections::HashSet<_> =
            report.files.iter().map(|file| &file.log).collect();
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        eprintln!(
            "Rebuilt {} log{} as {} file{} in {} (report: {})",
            logs.len(),
            plural(logs.len()),
            report.files.len(),
            plural(report.files.len()),
            dir.path().display(),
            report_path.display()
        );
        let time = |t: evtx::Timestamp| t.strftime("%Y-%m-%d %H:%M:%S").to_string();
        for file in &report.files {
            let missing = match file.missing.len() {
                0 => "no IDs missing".to_string(),
                gaps => format!(
                    "{} IDs missing in {gaps} gap{}",
                    file.missing_records(),
                    plural(gaps)
                ),
            };
            let found = file
                .sources
                .iter()
                .filter(|(_, count)| *count > 0)
                .map(|(source, count)| format!("{count} {source}"))
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!(
                "  {}: {} record{}, IDs {} to {} ({} to {} UTC), {missing}; {found}",
                file.file_name,
                file.records,
                plural(file.records as usize),
                file.first.event_record_id,
                file.last.event_record_id,
                time(file.first.timestamp),
                time(file.last.timestamp),
            );
        }
        if report.duplicates > 0 {
            eprintln!(
                "Dropped {} copies of records found more than once",
                report.duplicates
            );
        }
        if report.past_log_limit > 0 {
            eprintln!(
                "{} records name a log first seen after 4096 others, and are in the unknown \
                 log's file",
                report.past_log_limit
            );
        }
        if report.generations_not_written > 0 {
            eprintln!(
                "{} generation{} of a log had no record that could be written, and no file",
                report.generations_not_written,
                plural(report.generations_not_written as usize)
            );
        }
        let unreadable: u64 = report
            .inputs
            .iter()
            .map(|input| input.unreadable_records)
            .sum();
        let lone: u64 = report
            .inputs
            .iter()
            .filter_map(|input| input.carve)
            .map(|carve| carve.lone_records.total())
            .sum();
        let left_out = report.records_left_out();
        if left_out > 0 {
            eprintln!(
                "Left out {left_out} records: {unreadable} unreadable, {} that can't be \
                 written to render the same, {} too large for a chunk, {} past the limit of \
                 files, {lone} found outside the carved chunks that the carve could not write \
                 (see the warnings with -v)",
                report.not_rewritten, report.too_large, report.over_file_limit,
            );
        }
        // Files of another run, which the report does not name, would pass for this run's.
        let written: std::collections::HashSet<&str> = report
            .files
            .iter()
            .map(|file| file.file_name.as_str())
            .collect();
        let others = fs::read_dir(dir.path())
            .with_context(|| format!("Failed to read the directory {}", dir.path().display()))?
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.to_lowercase().ends_with(".evtx") && !written.contains(name.as_ref())
            })
            .count();
        if others > 0 {
            eprintln!(
                "warning: {} holds {others} other .evtx file{} that this run did not write and \
                 its report does not list",
                dir.path().display(),
                plural(others)
            );
        }
        // The exit status says what the report says.
        if report.is_incomplete() {
            self.missing = Incomplete {
                records: left_out,
                chunks: report
                    .inputs
                    .iter()
                    .map(|input| input.unreadable_chunks)
                    .sum(),
                unread_bytes: report
                    .inputs
                    .iter()
                    .filter_map(|input| input.carve)
                    .map(|carve| carve.unreadable_bytes)
                    .sum(),
            };
        }
        Ok(())
    }

    /// Fails when something is missing from the output: a script must be able to tell.
    fn finish(&self) -> Result<()> {
        if self.missing != Incomplete::default() {
            return Err(self.missing.into());
        }
        Ok(())
    }

    /// Create the `-f` output file. This comes after the input, the template cache and the
    /// `.MTA` file have been opened, so that a run that can't start leaves an existing file as
    /// it was: creating it empties it.
    fn open_output(&mut self) -> Result<()> {
        let Some(path) = self.output_file.take() else {
            return Ok(());
        };
        let file = Self::create_output_file(&path).with_context(|| {
            format!(
                "An error occurred while creating output file at `{}`",
                path.display()
            )
        })?;
        self.output = Box::new(BufWriter::new(file));
        Ok(())
    }

    fn dump<T: Read + Seek>(&mut self, parser: EvtxParser<T>) -> Result<()> {
        self.open_output()?;
        let mut parser = parser.with_configuration(self.parser_settings.clone());
        let header = parser.header();
        // With logging on, the parser's own warning says this.
        if !header.validate_checksum() && self.verbosity_level.is_none() {
            eprintln!(
                "warning: the file header's CRC32 is invalid (stored {:#010x}, computed {:#010x}); reading the file anyway",
                header.checksum, header.computed_checksum
            );
        }

        match self.output_format {
            EvtxOutputFormat::XML => {
                for chunk in parser.chunks_xml_bytes(self.show_record_number) {
                    self.dump_chunk(chunk)?
                }
            }
            EvtxOutputFormat::JSON => {
                for chunk in parser.chunks_json_bytes(self.show_record_number) {
                    self.dump_chunk(chunk)?
                }
            }
        };

        // Dropping the buffer flushes it too, but ignores a failed write.
        self.output.flush()?;
        Ok(())
    }

    /// The input file, or a copy of stdin.
    fn open_input(&self) -> Result<File> {
        if Self::is_stdin_input(&self.input) {
            let mut tmp =
                tempfile().context("Failed to create temporary file for stdin buffering")?;

            let mut stdin = io::stdin().lock();
            let bytes_copied =
                io::copy(&mut stdin, &mut tmp).context("Failed to read EVTX data from stdin")?;

            if bytes_copied == 0 {
                bail!("No input received on stdin");
            }

            tmp.seek(SeekFrom::Start(0))
                .context("Failed to rewind stdin buffer")?;
            Ok(tmp)
        } else {
            File::open(&self.input)
                .with_context(|| format!("Failed to open evtx file at: {}", &self.input.display()))
        }
    }

    fn is_stdin_input(path: &Path) -> bool {
        if path.as_os_str() == "-" {
            return true;
        }

        // Common Unix aliases for stdin.
        // Note: we intentionally accept these even if stdin is seekable (e.g. redirected from a file),
        // since the intent is explicit and buffering is still correct.
        path == Path::new("/dev/stdin")
            || path == Path::new("/dev/fd/0")
            || path == Path::new("/proc/self/fd/0")
    }

    /// Refuse an output file that this run can't or mustn't write, without touching it.
    /// `inputs` are the files the run reads. If `prompt` is passed, will display a
    /// confirmation prompt before overwriting a file.
    fn check_output_file<'a>(
        p: &Path,
        prompt: bool,
        inputs: impl Iterator<Item = &'a Path>,
    ) -> Result<()> {
        if p.is_dir() {
            bail!(
                "There is a directory at {}, refusing to overwrite",
                p.display()
            );
        }
        if p.parent().is_none() {
            bail!("Output file cannot be root.");
        }
        if !p.exists() {
            return Ok(());
        }
        // Creating the output empties it, under any of its names (a link, another spelling).
        for input in inputs {
            if is_same_file(input, p) {
                bail!(
                    "The output file {} is {}, which this run reads: refusing to overwrite it",
                    p.display(),
                    input.display()
                );
            }
        }
        if prompt {
            confirm(format!(
                "Are you sure you want to override output file at {}",
                p.display()
            ))?;
        }
        Ok(())
    }

    /// Create (or empty) an output file that `check_output_file` has accepted.
    fn create_output_file(p: &Path) -> Result<File> {
        if let Some(parent) = p.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        Ok(File::create(p)?)
    }

    /// Write one rendered chunk: a single `write_all` on the common path, or a
    /// per-record walk when filtering/numbering/error handling requires it.
    fn dump_chunk(&mut self, chunk: RenderedChunk) -> Result<()> {
        let plain = self.ranges.is_none();
        let has_errors = chunk
            .items
            .iter()
            .any(|item| matches!(item, RenderedChunkItem::Failed(_)));

        if plain && !has_errors {
            self.output.write_all(&chunk.data)?;
            return Ok(());
        }

        let mut start = 0usize;
        for item in chunk.items {
            match item {
                RenderedChunkItem::Record {
                    event_record_id,
                    end,
                } => {
                    let range_filter = if let Some(ranges) = &self.ranges {
                        ranges.contains(&(event_record_id as usize))
                    } else {
                        true
                    };

                    if range_filter {
                        self.output.write_all(&chunk.data[start..end])?;
                    }
                    start = end;
                }
                // This error is non fatal.
                RenderedChunkItem::Failed(e) => {
                    // A record that `--events` leaves out is not one this run was asked for.
                    // (`--stop-after-one-error` is for finding any record that fails.)
                    if let (Some(ranges), EvtxError::FailedToParseRecord { record_id, .. }) =
                        (&self.ranges, &e)
                        && !ranges.contains(&(*record_id as usize))
                        && !self.stop_after_error
                    {
                        continue;
                    }
                    match e {
                        EvtxError::FailedToParseChunk { .. } => self.missing.chunks += 1,
                        _ => self.missing.records += 1,
                    }
                    eprintln!(
                        "{:?}",
                        anyhow::Error::from(e).context("Failed to dump the next record.")
                    );

                    if self.stop_after_error {
                        bail!("Stopped after error");
                    }
                }
            }
        }

        Ok(())
    }

    fn try_to_initialize_logging(&self) -> Result<()> {
        if let Some(level) = self.verbosity_level {
            simplelog::WriteLogger::init(
                level.to_level_filter(),
                simplelog::Config::default(),
                io::stderr(),
            )
            .with_context(|| "Failed to initialize logging")?;
        }

        Ok(())
    }
}

/// `-o jsonl` implies `flag`; warn when both are passed.
fn flag_or_jsonl(matches: &ArgMatches, flag: &str) -> bool {
    let set = matches.get_flag(flag);
    let jsonl = matches
        .get_one::<String>("output-format")
        .is_some_and(|fmt| fmt == "jsonl");
    if set && jsonl {
        eprintln!("no need to pass both `--{flag}` and `-o jsonl`");
    }
    set || jsonl
}

#[derive(Clone)]
struct Ranges(Vec<RangeInclusive<usize>>);

impl Ranges {
    fn contains(&self, number: &usize) -> bool {
        self.0.iter().any(|r| r.contains(number))
    }
}

impl FromStr for Ranges {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut res = vec![];

        for range in s.split(',') {
            let (start, stop) = range.split_once('-').unwrap_or((range, range));
            match (start.parse::<usize>(), stop.parse::<usize>()) {
                (Ok(start), Ok(stop)) if start > stop => {
                    bail!("Range {range} ends before it starts and holds no record ID")
                }
                (Ok(start), Ok(stop)) => res.push(start..=stop),
                _ => bail!("Expected range to be a positive number, got: {}", range),
            }
        }

        Ok(Ranges(res))
    }
}

fn parse_ansi_codec(label: &str) -> Result<AnsiCodec, String> {
    let codec = encoding_rs::Encoding::for_label(label.as_bytes()).ok_or_else(|| {
        format!(
            "unknown encoding `{label}`; expected an Encoding Standard label such as windows-1252"
        )
    })?;
    if !codec.is_ascii_compatible() {
        return Err(format!(
            "`{label}` is not an ASCII-compatible encoding; ANSI strings cannot be UTF-16"
        ));
    }
    Ok(codec)
}

fn matches_ranges(value: &str) -> Result<Ranges, String> {
    Ranges::from_str(value).map_err(|e| e.to_string())
}

#[test]
fn test_ranges() {
    assert!(matches_ranges("1-2,3,4-5,6-7,8-9").is_ok());
    assert!(matches_ranges("1").is_ok());
    assert!(matches_ranges("1-").is_err());
    assert!(matches_ranges("-2").is_err());
    assert!(matches_ranges("3-3").is_ok());
    assert!(matches_ranges("5-3").is_err());
}

#[test]
fn test_parse_ansi_codec() {
    assert_eq!(
        parse_ansi_codec("windows-1252").unwrap().name(),
        "windows-1252"
    );
    assert_eq!(parse_ansi_codec("cp1252").unwrap().name(), "windows-1252");
    assert_eq!(
        parse_ansi_codec("WINDOWS-1251").unwrap().name(),
        "windows-1251"
    );
    assert!(parse_ansi_codec("utf-16le").is_err());
    assert!(parse_ansi_codec("cp437").is_err());
    assert!(parse_ansi_codec("no-such-encoding").is_err());
}

fn main() -> Result<()> {
    match run_cli() {
        // A reader that stops early, such as `head`, closes the pipe: that ends the output, as
        // it does for other command-line tools, rather than being an error.
        Err(error) if is_broken_pipe(&error) => Ok(()),
        Err(error) if error.is::<Incomplete>() => {
            eprintln!("Error: {error}");
            std::process::exit(INCOMPLETE_EXIT_CODE)
        }
        result => result,
    }
}

/// Asks the user `prompt`, and fails unless they agree.
fn confirm(prompt: String) -> Result<()> {
    match Confirm::new().with_prompt(prompt).default(false).interact() {
        Ok(true) => Ok(()),
        Ok(false) => bail!("Cancelled"),
        Err(_e) => bail!("Failed to display confirmation prompt"),
    }
}

/// Whether `a` and `b` are one file, under any of its names (a link, another spelling).
fn is_same_file(a: &Path, b: &Path) -> bool {
    same_file::is_same_file(a, b).unwrap_or(false)
}

/// The exit status of a run that wrote everything it could read, but could not read it all.
/// A failure that stops the run exits with 1, and clap exits with 2 for arguments it refuses.
const INCOMPLETE_EXIT_CODE: i32 = 3;

/// What a run could not read. Its output is complete but for these.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error(
    "could not read {records} record(s), {chunks} chunk(s) and {unread_bytes} byte(s) of the input: \
     they are missing from the output (see the errors above)"
)]
struct Incomplete {
    records: u64,
    chunks: u64,
    /// Bytes of a carved source that could not be read.
    unread_bytes: u64,
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    })
}

fn run_cli() -> Result<()> {
    let cmd = Command::new("EVTX Parser")
        .version(env!("CARGO_PKG_VERSION"))
        .author("Omer B. <omerbenamram@gmail.com>")
        .about("Utility to parse EVTX files")
        .arg(
            Arg::new("INPUT")
                .required(false)
                .help("Input EVTX file path, or '-' to read from stdin. Required unless using a subcommand."),
        )
        .arg(
            Arg::new("num-threads")
                .short('t')
                .long("threads")
                .default_value("0")
                .value_parser(clap::value_parser!(u32).range(0..))
                .help("Sets the number of worker threads, defaults to number of CPU cores."),
        )
        .arg(
            Arg::new("output-format")
                .short('o')
                .long("format")
                .value_parser(["json", "xml", "jsonl"])
                .default_value("xml")
                .help("Sets the output format")
                .long_help(indoc!(
                r#"Sets the output format:
                     "xml"   - prints XML output.
                     "json"  - prints JSON output.
                     "jsonl" - (jsonlines) same as json with --no-indent --dont-show-record-number
                "#)),
        )
        .arg(
            Arg::new("output-target")
                .long("output")
                .short('f')
                .action(ArgAction::Set)
                .help(indoc!("Writes output to the file specified instead of stdout, errors will still be printed to stderr.
                       Will ask for confirmation before overwriting files, to allow overwriting, pass `--no-confirm-overwrite`
                       Will create parent directories if needed.")),
        )
        .arg(
            Arg::new("no-confirm-overwrite")
                .long("no-confirm-overwrite")
                .action(ArgAction::SetTrue)
                .help(indoc!("When set, will not ask for confirmation before overwriting files, useful for automation")),
        )
        .arg(
            Arg::new("event-ranges")
                .long("events")
                .action(ArgAction::Set)
                .value_parser(matches_ranges)
                .help(indoc!("When set, only the records with these event record IDs (`EventRecordID`) are output,
                and only their errors are reported.
                For example:
                    --events=1 outputs the record whose ID is 1.
                    --events=0-10,20-30 outputs the records with IDs 0 to 10 and 20 to 30.
                ")),
        )
        .arg(
            Arg::new("validate-checksums")
                .long("validate-checksums")
                .action(ArgAction::SetTrue)
                .help(indoc!("When set, chunks with invalid checksums will not be parsed. \
                Usually dirty files have bad checksums, so using this flag will result in fewer records.")),
        )
        .arg(
            Arg::new("recover-records")
                .long("recover-records")
                .action(ArgAction::SetTrue)
                .help("Also carve deleted/stale records from unallocated chunk space (cleared chunks, chunk slack)."),
        )
        .arg(
            Arg::new("carve")
                .long("carve")
                .action(ArgAction::SetTrue)
                .help(indoc!("Treats INPUT as raw data (a disk image, unallocated space, a memory dump, a damaged log) and
                parses the EVTX chunks found anywhere in it, skipping copies of a chunk already found. Also finds the chunks of logs
                that NTFS compressed (LZNT1), with any cluster size. Prints how many it found; with -v, where
                each one is, and which were compressed. Combine with --recover-records to also carve their slack.
                A chunk split across fragments of its file is put together from its pieces when its events CRC32
                proves the join (or, without a CRC32, its records follow each other to its free space); it prints
                how many were, and with -v where their pieces are. A chunk whose join can't be proven keeps its
                records up to the break.
                It also finds records outside every chunk (their chunk header is gone) and finds their
                templates: in the record itself, in the rest of its lost chunk, in the carved chunks and
                other such records (by template GUID, or by template ID and value types), or in the
                --wevt-cache, or in the template manifests (WEVT_TEMPLATE resources) of the event
                providers' DLLs and EXEs that INPUT holds, which it also finds. A record whose template is
                found nowhere comes out with its values under <UnknownTemplate>, one <ValueN Type=\"...\">
                element each. With -v, it lists each such record and where its template came from, and
                where each template manifest is.")),
        )
        .arg(
            Arg::new("rebuild")
                .long("rebuild")
                .value_name("DIR")
                .value_parser(clap::value_parser!(PathBuf))
                // What it can't do: print records, or present them otherwise.
                .conflicts_with_all([
                    "output-target",
                    "event-ranges",
                    "output-format",
                    "no-indent",
                    "separate-json-attributes",
                    "no-show-record-number",
                    "mta",
                    "messages",
                    "messages-locale",
                    "stop-after-one-error",
                ])
                .help(indoc!("Writes the records as EVTX files into DIR instead of printing them, a set of files for each log.
                A log is a Channel on a Computer, as each record's System element names them: Security_PC1.evtx,
                Microsoft-Windows-Sysmon%4Operational_PC1.evtx. Records whose System element does not name both
                go to unknown-log.evtx. Each record renders as it does when printed. A log whose record IDs repeat
                (it was cleared and started again) comes out in a file for each generation: the oldest has the
                log's name, later ones _gen2, _gen3, ... A record found more than once is written once. Also writes
                rebuild-report.json: for each file, its records, first and last record ID and time, where they were
                found, and each range of record IDs that is missing, with the records on either side; and what
                could not be read or written. Prints a summary, and exits with 3 when anything was lost. Works with
                --carve, and on an EVTX file (the records of a damaged log come out in new, undamaged files). Takes
                --recover-records, --validate-checksums, --ansi-codec, --threads, and --wevt-cache with --carve.
                DIR is created if needed; if it holds files, asks before replacing those with the same names, unless
                --no-confirm-overwrite. It never replaces INPUT.")),
        )
        .arg(
            Arg::new("no-indent")
                .long("no-indent")
                .action(ArgAction::SetTrue)
                .help("When set, output will not be indented."),
        )
        .arg(
            Arg::new("separate-json-attributes")
                .long("separate-json-attributes")
                .action(ArgAction::SetTrue)
                .help("If outputting JSON, XML Element's attributes will be stored in a separate object named '<ELEMENTNAME>_attributes', with <ELEMENTNAME> containing the value of the node."),
        )
        .arg(
            Arg::new("no-show-record-number")
                .long("dont-show-record-number")
                .action(ArgAction::SetTrue)
                .help("When set, `Record <id>` will not be printed."),
        )
        .arg(
            Arg::new("ansi-codec")
                .long("ansi-codec")
                .value_parser(parse_ansi_codec)
                .default_value(encoding_rs::WINDOWS_1252.name())
                .help("Code page for ANSI strings. An Encoding Standard label such as windows-1252 (the default), windows-1251, or gbk."),
        );

    let matches = cmd
        // Offline WEVT template cache: fallback for records whose embedded EVTX templates are
        // missing/corrupt (common in carved/dirty logs).
        .arg(
            Arg::new("wevt-cache")
                .long("wevt-cache")
                .value_name("WEVTCACHE")
                .help("Path to a WEVT template cache file (`.wevtcache`). When set, evtx_dump will try to render records using this cache if the embedded EVTX template expansion fails."),
        )
        .arg(
            Arg::new("mta")
                .long("mta")
                .value_name("MTA")
                .value_parser(clap::value_parser!(PathBuf))
                .help("Path to an .MTA file (LocaleMetaData\\<log>_<LCID>.MTA, written next to logs saved with display information). Adds each event's localized message, level, task, opcode and keyword names as a RenderingInfo element. It must be the file saved with this log: an event's message is found by the record's position and EventRecordID, which a record of another log (or one found by --carve or --recover-records) can have too."),
        )
        .arg(
            Arg::new("messages")
                .long("messages")
                .value_name("PATH")
                .action(ArgAction::Append)
                .value_parser(clap::value_parser!(PathBuf))
                .help("A copy of a Windows binaries folder (such as C:\\Windows\\System32, with its en-US folder), or one provider binary. Adds each event's message, level, task, opcode and keyword names from the providers' manifests and message tables as a RenderingInfo element. Can be given more than once. Strings from --mta win. Slows rendering down several times."),
        )
        .arg(
            Arg::new("messages-locale")
                .long("messages-locale")
                .value_name("LOCALE")
                .requires("messages")
                .help("The folder next to each binary that holds its .mui file for --messages (default: en-US)."),
        )
        .arg(
            Arg::new("stop-after-one-error")
                .long("stop-after-one-error")
                .action(ArgAction::SetTrue)
                .help("When set, will exit after any failure of reading a record, also one that --events leaves out. Useful for debugging."),
        )
        .arg(Arg::new("verbose")
            .short('v')
            .action(ArgAction::Count)
            .help(indoc!(r#"
            Sets debug prints level for the application:
                -v   - info
                -vv  - debug
                -vvv - trace
            NOTE: trace output is only available in debug builds, as it is extremely verbose."#))
        )
        .subcommand(extract_wevt_templates::command())
        .subcommand(dump_template_instances::command())
        .subcommand(apply_wevt_cache::command())
        .subcommand(info::command())
        .get_matches();

    // The cache serves only the carve's records found outside every chunk: a rebuild writes
    // the templates that the chunks hold.
    if matches.get_one::<PathBuf>("rebuild").is_some()
        && matches.get_one::<String>("wevt-cache").is_some()
        && !matches.get_flag("carve")
    {
        clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            "--wevt-cache can't be used with --rebuild without --carve: the rebuild writes the \
             templates that the chunks hold\n",
        )
        .exit();
    }

    match matches.subcommand() {
        Some(("extract-wevt-templates", m)) => return extract_wevt_templates::run(m),
        Some(("dump-template-instances", m)) => return dump_template_instances::run(m),
        Some(("apply-wevt-cache", m)) => return apply_wevt_cache::run(m),
        Some(("info", m)) => return info::run(m),
        _ => {}
    }

    if matches.get_one::<String>("INPUT").is_none() {
        bail!("Missing INPUT. Provide an EVTX file path, or use a subcommand (try `--help`).");
    }

    EvtxDump::from_cli_matches(&matches)?.run()?;

    Ok(())
}
