use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, ArgMatches, Command};
use dialoguer::Confirm;
use indoc::indoc;

use evtx::carve::{CarveOptions, CarvedEvtx, ChunkOrigin};
use evtx::err::EvtxError;
use evtx::{
    AnsiCodec, EvtxParser, ParserSettings, RenderFormat, RenderOptions, RenderedChunk,
    RenderedChunkItem, Timestamp,
};
use log::Level;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, Write};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::thread;
use tempfile::tempfile;

#[path = "evtx_dump/apply_wevt_cache.rs"]
mod apply_wevt_cache;
#[path = "evtx_dump/dump_template_instances.rs"]
mod dump_template_instances;
#[path = "evtx_dump/extract_wevt_templates.rs"]
mod extract_wevt_templates;
#[path = "evtx_dump/info.rs"]
mod info;
#[path = "evtx_dump/rebuild.rs"]
mod rebuild;

struct EvtxDump {
    parser_settings: ParserSettings,
    input: PathBuf,
    render: RenderOptions,
    /// Where the records go: stdout, until `open_output` has created the `-f` file.
    output: Box<dyn Write + Send>,
    /// The `-f` file, until it has been created.
    output_file: Option<PathBuf>,
    /// Whether the `-f` file was there when the options were checked. It is then none of the
    /// files the run reads, and the user has agreed to lose its content.
    overwrite_output: bool,
    verbosity_level: Option<Level>,
    stop_after_error: bool,
    /// When set, only the records whose event record IDs are in these ranges are output.
    ranges: Option<Ranges>,
    /// What could not be read, and so is missing from the output.
    missing: Missing,
    /// Whether the input is raw data to carve chunks from, rather than an EVTX file.
    carve: bool,
    /// The `--wevt-cache`, which carving also finds lone records' templates in.
    wevt_cache: Option<std::sync::Arc<evtx::wevt_templates::WevtCache>>,
}

impl EvtxDump {
    pub fn from_cli_matches(matches: &ArgMatches) -> Result<Self> {
        let input = matches
            .get_one::<PathBuf>("INPUT")
            .expect("required")
            .clone();

        let format = match matches
            .get_one::<String>("output-format")
            .expect("has default")
            .as_str()
        {
            "json" | "jsonl" => RenderFormat::Json,
            _ => RenderFormat::Xml,
        };

        let no_indent = flag_or_jsonl(matches, "no-indent");

        let separate_json_attrib_flag = matches.get_flag("separate-json-attributes");
        let render = RenderOptions {
            format,
            record_numbers: !flag_or_jsonl(matches, "no-show-record-number"),
        };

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

        let verbosity_level = verbosity(matches);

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
        let overwrite_output = match &output_file {
            Some(output_file) => Self::check_output_file(
                output_file,
                !matches.get_flag("overwrite"),
                &input,
                wevt_cache_path.into_iter().chain(mta_path).chain(
                    messages_paths
                        .clone()
                        .into_iter()
                        .flatten()
                        .map(PathBuf::as_path),
                ),
            )?,
            None => false,
        };

        let wevt_cache = load_wevt_cache(wevt_cache_path)?;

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
            render,
            output: Box::new(BufWriter::new(io::stdout())),
            output_file,
            overwrite_output,
            verbosity_level,
            stop_after_error,
            ranges: event_ranges,
            missing: Missing::default(),
            carve,
            wevt_cache,
        })
    }

    /// Main entry point for `EvtxDump`
    pub fn run(&mut self) -> Result<()> {
        init_logging(self.verbosity_level);

        let input = open_input(&self.input)
            .with_context(|| format!("Failed to open {}", self.input.display()))?;
        if self.carve {
            let options = carve_options(self.wevt_cache.as_ref());
            let mut carved = CarvedEvtx::with_options(input, options)
                .with_context(|| format!("Failed to carve chunks from {}", self.input.display()))?;
            if !describe_carve(&self.input, &carved) {
                bail!(
                    "No EVTX chunks or records were found in {}",
                    self.input.display()
                );
            }
            self.open_output()?;
            let (settings, render) = (self.parser_settings.clone(), self.render);
            carved.try_for_each_rendered_chunk(settings, render, |chunk| self.dump_chunk(chunk))?;
            self.flush_output()?;
            // describe_carve already reported records that were too large.
            let losses = carved.lone_record_losses();
            let left_out = losses.total() - losses.too_large;
            if left_out > 0 {
                eprintln!(
                    "Left out {left_out} {} outside the carved chunks. Of those, {} could not be \
                     read again from {}, {} changed since the scan and {} had unreadable BinXML. \
                     See the warnings above.",
                    plural(left_out, "record", "records"),
                    losses.unreadable,
                    self.input.display(),
                    losses.changed,
                    losses.unparsable,
                );
            }
            self.missing.records += losses.total();
            self.missing.unread_bytes = carved.unreadable_bytes();
            self.missing.searches_stopped = carved.searches_stopped();
            return self.finish();
        }
        let parser = if is_stdin_input(&self.input) {
            EvtxParser::from_file(input).context("Failed to parse EVTX data from stdin")
        } else {
            EvtxParser::from_file(input)
                .with_context(|| format!("Failed to open evtx file at: {}", self.input.display()))
        }?;
        self.dump(parser)?;
        self.finish()
    }

    /// Fails when something is missing from the output: a script must be able to tell.
    fn finish(&self) -> Result<()> {
        if self.missing != Missing::default() {
            let Missing {
                records,
                chunks,
                unread_bytes,
                searches_stopped,
            } = self.missing;
            let stopped = match searches_stopped {
                0 => String::new(),
                n => format!(
                    ", and the search for the rest of {n} cut {} stopped at its limit",
                    plural(n, "chunk", "chunks")
                ),
            };
            return Err(Incomplete(format!(
                "could not read {records} {}, {chunks} {} and {unread_bytes} {} of the \
                 input{stopped}. See the errors above for what is missing from the output.",
                plural(records, "record", "records"),
                plural(chunks, "chunk", "chunks"),
                plural(unread_bytes, "byte", "bytes"),
            ))
            .into());
        }
        Ok(())
    }

    /// Create the `-f` output file. This comes after the input, the template cache and the
    /// `.MTA` file have been opened, so that a run that can't start leaves an existing file as
    /// it was: creating it empties it. Without `-f` the records go to standard output, and a
    /// pipe there is enlarged on Linux.
    fn open_output(&mut self) -> Result<()> {
        let Some(path) = self.output_file.take() else {
            #[cfg(target_os = "linux")]
            enlarge_pipe(io::stdout());
            return Ok(());
        };
        let file = self.create_output_file(&path).with_context(|| {
            format!(
                "An error occurred while creating output file at `{}`",
                path.display()
            )
        })?;
        self.output = Box::new(BufWriter::new(file));
        Ok(())
    }

    fn dump(&mut self, parser: EvtxParser<File>) -> Result<()> {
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

        parser.try_for_each_rendered_chunk(self.render, |chunk| self.dump_chunk(chunk))?;
        self.flush_output()
    }

    /// Write what is still buffered. Dropping the buffer does that too, but ignores a failed write.
    fn flush_output(&mut self) -> Result<()> {
        Ok(self.output.flush()?)
    }

    /// Refuse an output file that this run can't or mustn't write, without touching it.
    /// `input` and `side_files` are the files the run reads. If `prompt` is passed, will display a
    /// confirmation prompt before overwriting a file. Returns whether a file is there to
    /// overwrite.
    fn check_output_file<'a>(
        p: &Path,
        prompt: bool,
        input: &Path,
        side_files: impl Iterator<Item = &'a Path>,
    ) -> Result<bool> {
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
            // `exists` follows a symbolic link. One that leads to no file is refused when the
            // output is created, which can be after long work. So say it now.
            if p.symlink_metadata().is_ok() {
                bail!(
                    "The output file {} is a symbolic link to a file that can't be found: \
                     refusing to write through it",
                    p.display()
                );
            }
            return Ok(false);
        }
        if !is_stdin_input(input) {
            refuse_input_as_output(p, [input])?;
        } else if stdin_identity().is_some_and(|stdin| path_identity(p) == Some(stdin)) {
            bail!(
                "The output file {} is the file that this run reads from standard input: \
                 refusing to overwrite it",
                p.display()
            );
        }
        refuse_input_as_output(p, side_files)?;
        if prompt {
            confirm(format!(
                "Are you sure you want to override output file at {}",
                p.display()
            ))?;
        }
        Ok(true)
    }

    /// Create the output file, or empty the one that `check_output_file` has accepted.
    fn create_output_file(&self, p: &Path) -> Result<File> {
        if let Some(parent) = p.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        if self.overwrite_output {
            return Ok(File::create(p)?);
        }
        // The check found no file here, so it compared none with the files the run reads. One
        // can be here now: `new/../input` is the input once this run has created `new`.
        File::create_new(p).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => anyhow::anyhow!(
                "no file was there when the options were checked, and one is there now: \
                 refusing to overwrite it"
            ),
            _ => e.into(),
        })
    }

    /// Write one rendered chunk: a single `write_all` on the common path, or a
    /// per-record walk when filtering/numbering/error handling requires it.
    fn dump_chunk(&mut self, chunk: &mut RenderedChunk) -> Result<()> {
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
        for item in chunk.items.drain(..) {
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
}

/// If `output` is a pipe, makes it hold more than a rendered chunk, which can be about 160 KiB.
/// Linux gives a pipe 64 KiB, so each chunk would block until the reader has taken most of it,
/// and both programs would sleep and wake several times for each chunk.
#[cfg(target_os = "linux")]
fn enlarge_pipe(output: impl std::os::fd::AsFd) {
    use rustix::pipe::{fcntl_getpipe_size, fcntl_setpipe_size};

    const SIZE: usize = 256 * 1024;
    // Neither call works on a file or a terminal, and the user's limit on pipes can refuse
    // the second. The output is the same without it, only slower.
    if fcntl_getpipe_size(&output).is_ok_and(|size| size < SIZE) {
        let _ = fcntl_setpipe_size(&output, SIZE);
    }
}

/// The log level that the `-v` flags in `matches` ask for: none, info, debug, or trace.
fn verbosity(matches: &ArgMatches) -> Option<Level> {
    match matches.get_count("verbose") {
        0 => None,
        1 => Some(Level::Info),
        2 => Some(Level::Debug),
        3 => Some(Level::Trace),
        _ => {
            eprintln!("using more than  -vvv does not affect verbosity level");
            Some(Level::Trace)
        }
    }
}

/// Starts logging to stderr at `level`, if one is given. A failure is printed, and the run
/// goes on without logs.
fn init_logging(level: Option<Level>) {
    let Some(level) = level else {
        return;
    };
    match log::set_logger(&StderrLogger) {
        Ok(()) => log::set_max_level(level.to_level_filter()),
        Err(err) => eprintln!("Failed to initialize logging: {err}"),
    }
}

/// Writes each log line to stderr: the time and the level, then the thread and the target for
/// debug and trace lines, and the source line for trace lines.
struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let time = Timestamp::now().strftime("%H:%M:%S");
        let mut line = format!("{time} [{}] ", record.level());
        if record.level() >= Level::Debug {
            line += &format!("{:?} {}: ", thread::current().id(), record.target());
        }
        if let (Level::Trace, Some(file), Some(at)) = (record.level(), record.file(), record.line())
        {
            line += &format!("[{file}:{at}] ");
        }
        line += &format!("{}\n", record.args());
        // One write for each line, so that the lines of several threads don't mix.
        let _ = io::stderr().write_all(line.as_bytes());
    }

    fn flush(&self) {}
}

fn is_stdin_input(path: &Path) -> bool {
    path == Path::new("-")
        || path == Path::new("/dev/stdin")
        || path == Path::new("/dev/fd/0")
        || path == Path::new("/proc/self/fd/0")
}

/// Both the parser and carver seek. Spool stdin to disk once.
fn open_input(path: &Path) -> io::Result<File> {
    if !is_stdin_input(path) {
        return File::open(path);
    }
    let mut file = tempfile()?;
    if io::copy(&mut io::stdin().lock(), &mut file)? == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "No input received on stdin",
        ));
    }
    file.rewind()?;
    Ok(file)
}

/// Loads the WEVT template cache at `path`, if one is given.
fn load_wevt_cache(
    path: Option<&Path>,
) -> Result<Option<std::sync::Arc<evtx::wevt_templates::WevtCache>>> {
    path.map(|path| {
        evtx::wevt_templates::WevtCache::load(path)
            .map(std::sync::Arc::new)
            .with_context(|| format!("Failed to load the template cache {}", path.display()))
    })
    .transpose()
}

/// The options of a carve that finds the templates of lone records in `wevt_cache` too.
fn carve_options(
    wevt_cache: Option<&std::sync::Arc<evtx::wevt_templates::WevtCache>>,
) -> CarveOptions {
    match wevt_cache {
        Some(cache) => CarveOptions::new().wevt_cache(std::sync::Arc::clone(cache)),
        None => CarveOptions::new(),
    }
}

/// Prints what a carve of `input` found on stderr, and with `-v` where each chunk, manifest and
/// lone record is. Returns whether it found any chunk or record.
fn describe_carve<R: Read + Seek>(input: &Path, carved: &CarvedEvtx<R>) -> bool {
    let input = input.display();
    let chunks = carved.chunk_offsets().len() as u64;
    eprintln!(
        "Carved {chunks} {} from {input}",
        plural(chunks, "chunk", "chunks")
    );
    let carved_chunks = || {
        carved
            .chunk_origins()
            .enumerate()
            .filter_map(|(n, origin)| match origin {
                ChunkOrigin::Carved(chunk) => Some((n, chunk)),
                _ => None,
            })
    };
    let reassembled = carved_chunks()
        .filter(|(_, chunk)| chunk.is_reassembled())
        .count() as u64;
    if reassembled > 0 {
        eprintln!(
            "Reassembled {reassembled} {} from fragments. Use -v for the offsets.",
            plural(reassembled, "chunk", "chunks")
        );
    }
    let stopped = carved.searches_stopped();
    if stopped > 0 {
        eprintln!(
            "The search for the rest of {stopped} cut {} stopped at its limit: records of {} may \
             be missing from the output. Use -v for the offsets.",
            plural(stopped, "chunk", "chunks"),
            plural(stopped, "that chunk", "those chunks")
        );
    }
    let manifests = carved.template_manifests();
    if !manifests.is_empty() {
        let count = manifests.len() as u64;
        let templates: usize = manifests
            .iter()
            .map(|manifest| manifest.template_count)
            .sum();
        eprintln!(
            "Found {count} template {} ({templates} {}) of event providers in {input}",
            plural(count, "manifest", "manifests"),
            plural(templates as u64, "template", "templates"),
        );
    }
    let lone = carved.lone_records();
    let in_chunks = lone.iter().filter(|record| record.chunk.is_some());
    let found = in_chunks.clone().count() as u64;
    if found > 0 {
        eprintln!(
            "Found {found} {} outside the carved chunks",
            plural(found, "record", "records"),
        );
        let synthetic = in_chunks
            .filter(|record| record.has_synthetic_template())
            .count() as u64;
        if synthetic > 0 {
            eprintln!(
                "Missing templates left {synthetic} {} with unnamed values",
                plural(synthetic, "isolated record", "isolated records")
            );
        }
    }
    let too_large = carved.lone_record_losses().too_large;
    if too_large > 0 {
        eprintln!(
            "Left out {too_large} {} outside the carved chunks because the data and template \
             would exceed the chunk size. Use -v for the offsets.",
            plural(too_large, "record", "records")
        );
    }
    let unreadable = carved.unreadable_bytes();
    if unreadable > 0 {
        eprintln!(
            "Skipped {unreadable} unreadable {} in {input}",
            plural(unreadable, "byte", "bytes")
        );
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
    for (number, chunk) in carved_chunks() {
        let offset = chunk.offset;
        let search = if chunk.search_stopped {
            "; cut short, and the search for its rest stopped at its limit"
        } else {
            ""
        };
        match chunk.compression {
            None => log::info!(
                "chunk {number}: offset {offset} ({offset:#x}){}{search}",
                pieces(chunk.extents)
            ),
            Some(compression) => log::info!(
                "chunk {number}: offset {offset} ({offset:#x}), NTFS-compressed: \
                 {} bytes of LZNT1 data, {}{}{search}",
                compression.compressed_len,
                compression.cluster_size.map_or_else(
                    || "cluster size unknown, only what decodes the same with each".to_string(),
                    |size| format!("{size}-byte clusters")
                ),
                pieces(chunk.extents)
            ),
        }
    }
    for manifest in manifests {
        let offset = manifest.offset;
        log::info!(
            "template manifest: offset {offset} ({offset:#x}), {} bytes declared, {} {} listed",
            manifest.size,
            manifest.template_count,
            plural(manifest.template_count as u64, "template", "templates")
        );
    }
    for record in lone {
        let offset = record.offset;
        let chunk = match record.chunk {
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
    // Not an empty log: nothing here to dump, which a script should hear about.
    !(carved.chunk_offsets().is_empty() && lone.is_empty())
}

/// `one` for a count of 1, else `many`.
fn plural(count: u64, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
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

/// Sets up glibc's allocator for the way `evtx_dump` uses it: several threads, each with blocks
/// that live as long as the program, and large output buffers.
///
/// - `M_TOP_PAD` gives each thread's heap almost 2 MiB of room at the start, and grows the main
///   heap by as much at a time. On its own, glibc grows a heap by what the next allocation needs,
///   often one page, and each step is a system call that holds up the page faults of the other
///   threads. The room stays under 2 MiB so that a kernel that uses huge pages wherever it can
///   does not spend one on a thread that fills a tenth of it.
/// - `M_MMAP_THRESHOLD` and `M_TRIM_THRESHOLD` keep a block under 4 MiB in a heap, and up to
///   8 MiB of freed memory with it. glibc learns both values from the blocks that a program
///   frees, but it stops when the program sets any parameter. With the values it starts from, it
///   maps and unmaps each block of 128 KiB or more that finds no room in a heap, and those calls
///   hold up the other threads too. A block of 4 MiB or more is still mapped, so a vector that
///   grows to hundreds of megabytes leaves no holes.
///
/// A heap that outgrows its first room grows in small steps again. 32-bit glibc is left alone:
/// a heap is at most 1 MiB there, and nothing was measured.
fn tune_glibc_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu", target_pointer_width = "64"))]
    // SAFETY: `mallopt` only sets a parameter of the allocator. It is safe to call at any time.
    unsafe {
        // The threshold goes first, and the rest only follows it: glibc must not stop learning
        // the threshold without getting one. glibc before 2.35 refuses one above 32 MiB.
        if libc::mallopt(libc::M_MMAP_THRESHOLD, 4 << 20) == 1 {
            libc::mallopt(libc::M_TRIM_THRESHOLD, 8 << 20);
            libc::mallopt(libc::M_TOP_PAD, (2 << 20) - (64 << 10));
        }
    }
}

fn main() -> Result<()> {
    tune_glibc_allocator();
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

/// Fails when `output` is one of `inputs`, the files the run reads, under any of its names (a
/// link, another spelling): creating the output empties it.
fn refuse_input_as_output<'a>(
    output: &Path,
    inputs: impl IntoIterator<Item = &'a Path>,
) -> Result<()> {
    // Where no file can be examined, no input is there to overwrite.
    let Some(output_id) = path_identity(output) else {
        return Ok(());
    };
    for input in inputs {
        if path_identity(input).as_ref() == Some(&output_id) {
            bail!(
                "The output file {} is {}, which this run reads: refusing to overwrite it",
                output.display(),
                input.display()
            );
        }
    }
    Ok(())
}

/// What tells a file from every other one, under any of its names: the device and inode numbers
/// on Unix, and an open handle elsewhere, because a Windows file ID holds only while the file
/// is open.
#[cfg(unix)]
type FileId = (u64, u64);
#[cfg(not(unix))]
type FileId = same_file::Handle;

/// The identity of the file at `path`, or `None` when it can't be examined. Such a file can't
/// be read either: the run then stops at that file, before it creates the output.
fn path_identity(path: &Path) -> Option<FileId> {
    // Unix gives a file's identity without opening it. Opening would wait on a named pipe.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
    }
    #[cfg(not(unix))]
    {
        same_file::Handle::from_path(path).ok()
    }
}

/// The identity of the file on standard input, which is a file after `< path`.
fn stdin_identity() -> Option<FileId> {
    let stdin = same_file::Handle::stdin().ok()?;
    #[cfg(unix)]
    {
        Some((stdin.dev(), stdin.ino()))
    }
    #[cfg(not(unix))]
    {
        Some(stdin)
    }
}

/// The exit status of a run that wrote everything it could read, but could not read it all.
/// A failure that stops the run exits with 1, and clap exits with 2 for arguments it refuses.
const INCOMPLETE_EXIT_CODE: i32 = 3;

/// An otherwise successful command with partial output.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct Incomplete(String);

/// What the dump could not read.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Missing {
    records: u64,
    chunks: u64,
    /// Bytes of a carved source that could not be read.
    unread_bytes: u64,
    /// Cut chunks of a carved source whose rest the search stopped looking for at its limit:
    /// what the source holds of them past the break may be missing.
    searches_stopped: u64,
}

fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::BrokenPipe)
    })
}

/// Parsing options shared by the dump and rebuild commands.
fn parser_args() -> [Arg; 5] {
    [
        Arg::new("num-threads")
            .short('t')
            .long("threads")
            .default_value("0")
            .value_parser(clap::value_parser!(u32))
            .help("Use 0 for automatic parallelism or 1 for serial parsing. A higher value is the most threads that a dump uses, up to one per core. A rebuild has the same pool of threads whatever the value, and queues up to twice that many chunks for it."),
        Arg::new("validate-checksums")
            .long("validate-checksums")
            .action(ArgAction::SetTrue)
            .help("Skip chunks with invalid checksums or unreadable headers, even with --recover-records. This can omit records from logs that were not closed cleanly."),
        Arg::new("recover-records")
            .long("recover-records")
            .action(ArgAction::SetTrue)
            .help("Also read deleted or stale records from cleared chunks and slack, and intact records from full chunks with damaged headers. Off by default."),
        Arg::new("ansi-codec")
            .long("ansi-codec")
            .value_parser(parse_ansi_codec)
            .default_value(encoding_rs::WINDOWS_1252.name())
            .help("Code page for ANSI strings, such as windows-1252, windows-1251 or gbk."),
        Arg::new("verbose")
            .short('v')
            .action(ArgAction::Count)
            .help("Show warnings and carved record locations. Use -vv for debug logs or -vvv for tracing in debug builds."),
    ]
}

fn run_cli() -> Result<()> {
    let matches = Command::new("EVTX Parser")
        .version(env!("CARGO_PKG_VERSION"))
        .author("Omer B. <omerbenamram@gmail.com>")
        .about("Read a Windows event log or rebuild logs from files and raw data")
        .override_usage("evtx_dump [OPTIONS] <INPUT>\n       evtx_dump <COMMAND> [ARGS]...")
        .subcommand_negates_reqs(true)
        .arg(
            Arg::new("INPUT")
                .required(true)
                .value_parser(clap::value_parser!(PathBuf))
                .help("Input EVTX file path, or '-' to read from stdin."),
        )
        .args(parser_args())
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
                .help("Write records to this file and create its parent directories if needed. Ask before replacing an existing file."),
        )
        .arg(
            Arg::new("overwrite")
                .long("overwrite")
                .alias("no-confirm-overwrite")
                .action(ArgAction::SetTrue)
                .help("Replace the output file without asking."),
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
        .subcommand(extract_wevt_templates::command())
        .subcommand(dump_template_instances::command())
        .subcommand(apply_wevt_cache::command())
        .subcommand(info::command())
        .subcommand(rebuild::command())
        .get_matches();

    // args_conflicts_with_subcommands can treat a subcommand name as the input
    // after a dump flag, e.g. `--validate-checksums rebuild --output logs`.
    match matches.subcommand() {
        Some((name, _)) if matches.args_present() => clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            format!("Put '{name}' first, followed by its inputs and options. See 'evtx_dump {name} --help'.\n"),
        ).exit(),
        Some(("extract-wevt-templates", m)) => extract_wevt_templates::run(m),
        Some(("dump-template-instances", m)) => dump_template_instances::run(m),
        Some(("apply-wevt-cache", m)) => apply_wevt_cache::run(m),
        Some(("info", m)) => info::run(m),
        Some(("rebuild", m)) => rebuild::run(m),
        _ => EvtxDump::from_cli_matches(&matches)?.run(),
    }
}
