//! Rebuilding logs: the records of an EVTX file or of a carve, written back as EVTX files, one
//! for each log, with a report of the record IDs that are missing from each.
//!
//! A carve ([`CarvedEvtx`]) gives the records of every log that the source held, mixed, in the
//! order found. [`CarvedEvtx::rebuild`] sorts them into the logs that they came from and writes
//! each log as an EVTX file that Event Viewer and other EVTX tools open. [`rebuild`] does the
//! same for any EVTX file, such as a damaged one: its records come out as clean logs.
//!
//! # Which log a record belongs to
//!
//! A record's log is named by the `Computer` and `Channel` elements of its `System` element:
//! a channel is one log on one computer, and a log file holds one channel. A record whose
//! `System` element does not name both (its template was not found, so that it has none) goes
//! to a log of its own for such records, named `unknown-log.evtx`. A computer that was renamed
//! names its records by its new name from then on: one log file comes out as two, whose record
//! IDs follow on from each other.
//!
//! One channel's records can still come from more than one log file: a log that was cleared
//! starts its record IDs at 1 again, and a log can be archived and a new one started. Such
//! *generations* of a log have record IDs in common. They are told apart as follows:
//!
//! - Two records of a log with the same ID, timestamp and content are one record, found twice
//!   (in a volume shadow copy, a backup, or a chunk's slack): it is written once, from the
//!   most certain place it was found (a whole chunk, then a compressed chunk, then a chunk's
//!   slack, then a lone record). [`RebuildReport::duplicates`] counts the copies dropped.
//! - The records of a log are taken in the order of their IDs. Each one goes on a generation
//!   whose last record has a lower ID: the one whose last record has the ID just before its own,
//!   if any, else the one whose last record's timestamp is the nearest to its own. When records
//!   with the same ID differ, each goes on another generation, in the order of how near their
//!   timestamps are to those of the generations' last records; one that is left starts a
//!   generation of its own.
//! - Each generation is a file. They are numbered in the order of their first records'
//!   timestamps: `<channel>_<computer>_gen1.evtx` is the oldest.
//!
//! Two records with the same ID are never in one file, and none is dropped but a copy. Two
//! generations whose record IDs do not overlap are one file, whose missing IDs show where one
//! ends and the other starts. The timestamps decide only between generations that a record
//! could go on: a log's timestamps can go back by hours (the clock is set at boot), so they
//! are not used to split one.
//!
//! # What is written
//!
//! Each record is read from its chunk and written into a new chunk with the names and the
//! template definitions that it uses, as Windows writes a chunk: each name and each template
//! definition once in the chunk, in the first record that uses it, and linked into the chunk's
//! string table (by the hash of the name) and template table (by the hash of the template's
//! GUID). Each record is padded with zeros to a multiple of 8 bytes, and a chunk's records end
//! 8 bytes before its end at the latest, as in every chunk of the sample logs. A file holds its
//! records in the order of their IDs, numbered from 1, in as few chunks as they fit in. Each
//! chunk's header names its first and last record numbers and IDs, where its last record and
//! its free space start, and the CRC32s of its records and of itself; the file header names
//! the number of chunks and the record ID after the last, is marked clean, and has its CRC32.
//!
//! What differs from a file that Windows writes:
//!
//! - The file has as many chunks as it needs, not the size that the log was set to.
//! - A record's BinXML is written anew. It renders the same, but its bytes can differ: a name
//!   or template definition that Windows wrote in an earlier record of the chunk, which is in
//!   another chunk here, is written in this one, and the order of a chunk's string table
//!   follows the records written.
//! - The records of a chunk differ from Windows' where they were found in other chunks: a chunk
//!   ends where the next record does not fit.
//! - Each file's header names format version 3.1, as the sample logs of Windows 7 to 10 do.
//! - A record whose template only the parser's WEVT cache gives (`ParserSettings::wevt_cache`)
//!   is not written: the rebuild writes the templates that the chunks hold. It is counted in
//!   [`RebuildReport::not_rewritten`].
//!
//! # Limits
//!
//! The rebuild holds an index of the records in memory (about 50 bytes for each), the
//! templates of all the logs, and a few chunks; not the records. It reads the source twice:
//! once to index the records, and once to write each log, from the chunks where its records
//! are. A log of more than 65,535 chunks (4 GiB) is written in parts (`_part2.evtx` on).
//!
//! A crafted source could name a log in every record. After 4,096 logs, the records of logs not
//! seen before go to `unknown-log`; after 128 generations of one log, or 16,384 files in all,
//! a record that would start one more is left out, and [`RebuildReport::over_limit`] counts it.
//!
//! A record that does not fit in a chunk with its names and template definitions is left out
//! ([`RebuiltLog::too_large`]): its ID is then among the missing ones.
//!
//! # Example
//!
//! ```no_run
//! use evtx::ParserSettings;
//! use evtx::carve::CarvedEvtx;
//! use evtx::carve::rebuild::DirectorySink;
//! use std::fs::File;
//!
//! let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
//! let mut sink = DirectorySink::new("rebuilt")?;
//! let report = carved.rebuild(&ParserSettings::new(), &mut sink)?;
//! for log in &report.logs {
//!     eprintln!("{}: {} records", log.file_name, log.records);
//!     for gap in &log.missing {
//!         eprintln!("  missing {}..={}", gap.first_id, gap.last_id);
//!     }
//! }
//! std::fs::write("rebuilt/rebuild-report.json", report.to_json().to_string())?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::hash_map::Entry as MapEntry;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;

use super::portable::{
    ChunkWriter, Fail, RecordToWrite, Request, Space, Template, Templates, Tok, ValueData,
    read_stream, read_template_at,
};
use super::{CarvedEvtx, Source, file_header};
use crate::binxml::ir::MAX_BINXML_NESTING;
use crate::binxml::tokens::token::{MORE, VALUE};
use crate::binxml::value_variant::value_ty::{ANSI_STRING, NULL, UTF16_STRING};
use crate::err::EvtxError;
use crate::evtx_parser::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE};
use crate::evtx_record::EVTX_RECORD_HEADER_SIZE;
use crate::utils::bytes;
use crate::utils::windows::filetime_to_timestamp;
use crate::{EvtxParser, ParserSettings, Timestamp};

/// The name of the file of records whose log is not known.
pub const UNKNOWN_LOG: &str = "unknown-log";
/// How many logs are told apart; the records of further logs go to [`UNKNOWN_LOG`].
const MAX_LOGS: usize = 4096;
/// How many generations one log may have.
const MAX_GENERATIONS: usize = 128;
/// How many generations all logs may have, which is how many files are written but for parts.
const MAX_FILES: usize = 16384;
/// The most chunks that a file header can count.
const MAX_CHUNKS: u64 = u16::MAX as u64;
/// How many chunks are kept when the logs are written.
const CHUNK_CACHE: usize = 32;
/// A `Computer` or `Channel` longer than this, in UTF-16 code units, is no name that Windows
/// writes: the record's log is taken to be unknown.
const MAX_NAME_LEN: usize = 1024;
/// How long a part of a file name may be, in bytes: file systems take 255.
const MAX_COMPUTER_PART: usize = 64;
const MAX_CHANNEL_PART: usize = 128;

/// Where a record that went into a rebuilt log was found. Of copies of one record, the one
/// found in the first of these places is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RecordSource {
    /// In a chunk, as it is in the source (or in an EVTX file).
    Chunk,
    /// In a chunk decoded from NTFS-compressed data.
    CompressedChunk,
    /// In the slack of a chunk, past its records (`ParserSettings::recover_records`).
    Slack,
    /// Outside every chunk (see [`CarvedEvtx::lone_records`]).
    LoneRecord,
}

/// How many of a log's records were found in each [`RecordSource`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceCounts {
    pub chunk: u64,
    pub compressed_chunk: u64,
    pub slack: u64,
    pub lone_record: u64,
}

impl SourceCounts {
    fn add(&mut self, source: RecordSource) {
        *match source {
            RecordSource::Chunk => &mut self.chunk,
            RecordSource::CompressedChunk => &mut self.compressed_chunk,
            RecordSource::Slack => &mut self.slack,
            RecordSource::LoneRecord => &mut self.lone_record,
        } += 1;
    }
}

/// A record's ID and timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecordPoint {
    pub event_record_id: u64,
    pub timestamp: Timestamp,
}

/// Record IDs that a rebuilt log does not have, between two that it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct MissingRange {
    /// The first ID missing.
    pub first_id: u64,
    /// The last ID missing.
    pub last_id: u64,
    /// The record before them: they were written after its timestamp.
    pub previous: RecordPoint,
    /// The record after them: they were written before its timestamp, if the clock did not go
    /// back.
    pub next: RecordPoint,
}

impl MissingRange {
    /// How many IDs are missing.
    pub fn count(&self) -> u64 {
        self.last_id - self.first_id + 1
    }
}

/// The log that records name in their `System` element.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct LogName {
    pub computer: String,
    pub channel: String,
}

/// One file that [`rebuild`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuiltLog {
    /// Its name, which is safe on any file system.
    pub file_name: String,
    /// The log of its records, or `None` for the records whose log is not known.
    pub log: Option<LogName>,
    /// Which generation of the log it holds, from 1, and how many there are (see the
    /// [module docs](self)).
    pub generation: usize,
    pub generations: usize,
    /// Which part of the generation it is, from 1: a generation of more than 65,535 chunks is
    /// written in parts.
    pub part: usize,
    /// How many records it holds, and in how many chunks.
    pub records: u64,
    pub chunks: u64,
    /// Its first and last records, by ID.
    pub first: RecordPoint,
    pub last: RecordPoint,
    /// The record IDs missing between its first and its last. For the records whose log is
    /// not known, which can come from many logs, these say little.
    pub missing: Vec<MissingRange>,
    /// Where its records were found.
    pub sources: SourceCounts,
    /// Records of it that were left out: one with its names and template definitions does not
    /// fit in a chunk.
    pub too_large: u64,
}

impl RebuiltLog {
    /// How many record IDs are missing in all.
    pub fn missing_records(&self) -> u64 {
        self.missing.iter().map(MissingRange::count).sum()
    }
}

/// What [`rebuild`] wrote, and what it left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuildReport {
    /// The files written, by name.
    pub logs: Vec<RebuiltLog>,
    /// Copies of a record that were dropped.
    pub duplicates: u64,
    /// Chunks that the parser could not read: their records are not in any file.
    pub unreadable_chunks: u64,
    /// Records that the parser could not read.
    pub unreadable_records: u64,
    /// Records whose BinXML could not be read to be written again: a name or template
    /// definition that they use can't be read.
    pub not_rewritten: u64,
    /// Records too large for a chunk with their names and template definitions.
    pub too_large: u64,
    /// Records left out because their log had too many generations, or all logs too many files.
    pub over_limit: u64,
}

impl RebuildReport {
    /// How many records were found but are not in any file.
    pub fn records_left_out(&self) -> u64 {
        self.unreadable_records + self.not_rewritten + self.too_large + self.over_limit
    }

    /// The report as JSON, with timestamps in RFC 3339.
    pub fn to_json(&self) -> serde_json::Value {
        let point = |point: &RecordPoint| {
            json!({
                "event_record_id": point.event_record_id,
                "timestamp": point.timestamp.to_string(),
            })
        };
        let logs: Vec<_> = self
            .logs
            .iter()
            .map(|log| {
                json!({
                    "file": log.file_name,
                    "computer": log.log.as_ref().map(|log| &log.computer),
                    "channel": log.log.as_ref().map(|log| &log.channel),
                    "generation": log.generation,
                    "generations": log.generations,
                    "part": log.part,
                    "records": log.records,
                    "chunks": log.chunks,
                    "first": point(&log.first),
                    "last": point(&log.last),
                    "missing_records": log.missing_records(),
                    "missing": log.missing.iter().map(|gap| json!({
                        "first_id": gap.first_id,
                        "last_id": gap.last_id,
                        "count": gap.count(),
                        "previous": point(&gap.previous),
                        "next": point(&gap.next),
                    })).collect::<Vec<_>>(),
                    "sources": {
                        "chunk": log.sources.chunk,
                        "compressed_chunk": log.sources.compressed_chunk,
                        "slack": log.sources.slack,
                        "lone_record": log.sources.lone_record,
                    },
                    "too_large": log.too_large,
                })
            })
            .collect();
        json!({
            "logs": logs,
            "duplicates": self.duplicates,
            "unreadable_chunks": self.unreadable_chunks,
            "unreadable_records": self.unreadable_records,
            "not_rewritten": self.not_rewritten,
            "too_large": self.too_large,
            "over_limit": self.over_limit,
        })
    }
}

/// Why a rebuild stopped.
#[derive(Debug, thiserror::Error)]
pub enum RebuildError {
    #[error("failed to read the EVTX data to rebuild")]
    Parse(#[from] EvtxError),
    #[error("failed to read chunk {chunk} again (at offset {offset})")]
    Read {
        chunk: u64,
        offset: u64,
        #[source]
        source: io::Error,
    },
    #[error("failed to write the rebuilt log `{file}`")]
    Write {
        file: String,
        #[source]
        source: io::Error,
    },
}

/// Where rebuilt logs are written: [`DirectorySink`] into a directory, [`MemorySink`] into
/// memory.
pub trait LogSink {
    type File: Write + Seek;
    /// A new, empty file called `file_name`, which is one safe file name.
    fn create(&mut self, file_name: &str) -> io::Result<Self::File>;
    /// The file is written.
    fn finish(&mut self, file_name: &str, file: Self::File) -> io::Result<()>;
}

/// Writes rebuilt logs into a directory. It refuses to replace a file that is there, unless
/// told to with [`overwrite`](Self::overwrite).
#[derive(Debug, Clone)]
pub struct DirectorySink {
    dir: PathBuf,
    overwrite: bool,
}

impl DirectorySink {
    /// Writes into `dir`, which is created if it is not there.
    pub fn new(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        Ok(DirectorySink {
            dir,
            overwrite: false,
        })
    }

    /// Whether a file of the same name that is in the directory is replaced. Off by default:
    /// then such a file is an error.
    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

impl LogSink for DirectorySink {
    type File = File;

    fn create(&mut self, file_name: &str) -> io::Result<File> {
        // The names come from `file_name_for`; this is a second check that one can't leave the
        // directory.
        if !is_safe_file_name(file_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{file_name}` is not a safe file name"),
            ));
        }
        let mut options = File::options();
        options.write(true);
        if self.overwrite {
            options.create(true).truncate(true);
        } else {
            options.create_new(true);
        }
        options.open(self.dir.join(file_name))
    }

    fn finish(&mut self, _file_name: &str, mut file: File) -> io::Result<()> {
        file.flush()?;
        file.sync_all()
    }
}

/// Keeps rebuilt logs in memory, by name, in the order written.
#[derive(Debug, Clone, Default)]
pub struct MemorySink {
    pub files: Vec<(String, Vec<u8>)>,
}

impl LogSink for MemorySink {
    type File = Cursor<Vec<u8>>;

    fn create(&mut self, _file_name: &str) -> io::Result<Self::File> {
        Ok(Cursor::new(Vec::new()))
    }

    fn finish(&mut self, file_name: &str, file: Self::File) -> io::Result<()> {
        self.files.push((file_name.to_string(), file.into_inner()));
        Ok(())
    }
}

impl<R: Read + Seek> CarvedEvtx<R> {
    /// Writes the records of the carve as EVTX files, one for each log (see
    /// [`rebuild`](mod@self)). `settings` say which records to take, as they say which the
    /// parser gives: with `recover_records`, those in the chunks' slack too, and with
    /// `validate_checksums`, none of a chunk whose CRC32s do not match.
    ///
    /// It reads the virtual file twice: [`lone_records_left_out`](Self::lone_records_left_out)
    /// is exact afterwards.
    pub fn rebuild<S: LogSink>(
        &mut self,
        settings: &ParserSettings,
        sink: &mut S,
    ) -> Result<RebuildReport, RebuildError> {
        let carved = self.offsets.len();
        let sources: Vec<RecordSource> = self
            .chunks
            .iter()
            .map(|chunk| match chunk.source {
                Source::Raw => RecordSource::Chunk,
                Source::Lznt1(_) => RecordSource::CompressedChunk,
            })
            .collect();
        let source_of = move |chunk: u64| {
            usize::try_from(chunk)
                .ok()
                .filter(|&chunk| chunk < carved)
                .map_or(RecordSource::LoneRecord, |chunk| sources[chunk])
        };
        rebuild_with(self, settings, &source_of, sink)
    }
}

/// Writes the records of an EVTX file (or of anything that reads as one) as EVTX files, one for
/// each log, in their order, without copies (see the [module docs](self)). `settings` say
/// which records to take, as they say which the parser gives.
///
/// For a clean log this writes one file with the same records. For a damaged one it writes the
/// records that can be read, in clean chunks with CRC32s that match.
///
/// ```no_run
/// use evtx::ParserSettings;
/// use evtx::carve::rebuild::{MemorySink, rebuild};
/// use std::fs::File;
///
/// let mut sink = MemorySink::default();
/// let settings = ParserSettings::new().recover_records(true);
/// let report = rebuild(File::open("dirty.evtx")?, &settings, &mut sink)?;
/// assert_eq!(report.logs.len(), sink.files.len());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn rebuild<R: Read + Seek, S: LogSink>(
    mut source: R,
    settings: &ParserSettings,
    sink: &mut S,
) -> Result<RebuildReport, RebuildError> {
    rebuild_with(&mut source, settings, &|_| RecordSource::Chunk, sink)
}

/// One record found: which log, where, and what.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Its log, by index, or `UNKNOWN`.
    log: u32,
    /// Its generation, once known, by number in its log (`LEFT_OUT` when it has none).
    generation: u32,
    id: u64,
    filetime: u64,
    /// Of what it renders, its ID and its timestamp (see [`content_hash`]): copies have the
    /// same.
    hash: u64,
    /// The chunk it is in, by number in the file, and where its BinXML is in it.
    chunk: u64,
    binxml_offset: u16,
    binxml_len: u16,
    source: RecordSource,
}

const UNKNOWN: u32 = u32::MAX;
const LEFT_OUT: u32 = u32::MAX;

/// The templates of all chunks, each once.
#[derive(Default)]
struct TemplateSet {
    list: Vec<Template>,
    by_hash: HashMap<u64, Vec<usize>>,
    /// The hash of each template's body, without its GUID, which is not rendered.
    body_hashes: Vec<u64>,
}

impl TemplateSet {
    fn add(&mut self, template: Template) -> usize {
        let mut hasher = DefaultHasher::new();
        template.hash(&mut hasher);
        let same = self.by_hash.entry(hasher.finish()).or_default();
        if let Some(&index) = same.iter().find(|&&index| self.list[index] == template) {
            return index;
        }
        same.push(self.list.len());
        let mut hasher = DefaultHasher::new();
        template.body.hash(&mut hasher);
        self.body_hashes.push(hasher.finish());
        self.list.push(template);
        self.list.len() - 1
    }
}

/// Hashes what a record renders: its tokens, with each template instance's template body and
/// values, but not the template's GUID or ID, which are not rendered. A copy of a record whose
/// template definition was damaged there only (a chunk's slack) is the same record.
fn content_hash(toks: &[Tok], templates: &TemplateSet, hasher: &mut DefaultHasher) {
    for tok in toks {
        match tok {
            Tok::Instance(instance) => {
                0xffu8.hash(hasher);
                templates.body_hashes[instance.template].hash(hasher);
                instance.values.len().hash(hasher);
                for value in &instance.values {
                    (value.value_type, value.padding).hash(hasher);
                    match &value.data {
                        ValueData::Bytes(bytes) => bytes.hash(hasher),
                        ValueData::BinXml(toks) => content_hash(toks, templates, hasher),
                    }
                }
            }
            tok => tok.hash(hasher),
        }
    }
}

/// Finds the templates of a chunk's records where the chunk has them, each once in `set`.
struct ChunkTemplates<'a> {
    chunk: &'a [u8],
    /// The template at each definition offset read so far, `None` when it can't be read.
    defs: &'a mut HashMap<u32, Option<usize>>,
    set: &'a mut TemplateSet,
    /// Whether a template could not be read: then the record can't be written.
    failed: bool,
}

impl Templates for ChunkTemplates<'_> {
    fn find(&mut self, request: &Request<'_>) -> usize {
        let found = match self.defs.entry(request.def_offset) {
            MapEntry::Occupied(entry) => *entry.get(),
            MapEntry::Vacant(entry) => {
                let template = read_template_at(Space::Parsed(self.chunk), request.def_offset);
                *entry.insert(template.ok().map(|template| self.set.add(template)))
            }
        };
        found.unwrap_or_else(|| {
            self.failed = true;
            usize::MAX
        })
    }

    fn mark(&self) -> usize {
        usize::from(self.failed)
    }

    fn rewind(&mut self, mark: usize) {
        self.failed = mark != 0;
    }
}

/// Reads the BinXML at `range` of `chunk`.
fn read_record_body(
    chunk: &[u8],
    start: usize,
    len: usize,
    defs: &mut HashMap<u32, Option<usize>>,
    set: &mut TemplateSet,
) -> Result<Vec<Tok>, Fail> {
    let mut templates = ChunkTemplates {
        chunk,
        defs,
        set,
        failed: false,
    };
    let body = read_stream(
        Space::Parsed(chunk),
        start,
        start + len,
        false,
        &mut templates,
        0,
    )?;
    if templates.failed {
        return Err("a template definition can't be read");
    }
    Ok(body)
}

/// What the first pass gathers.
#[derive(Default)]
struct Index {
    entries: Vec<Entry>,
    logs: Vec<LogName>,
    by_name: HashMap<LogName, u32>,
    templates: TemplateSet,
    report: RebuildReport,
}

fn rebuild_with<R: Read + Seek, S: LogSink>(
    source: &mut R,
    settings: &ParserSettings,
    source_of: &dyn Fn(u64) -> RecordSource,
    sink: &mut S,
) -> Result<RebuildReport, RebuildError> {
    let mut index = Index::default();
    index_records(source, settings, source_of, &mut index)?;
    let generations = assign_generations(&mut index);
    write_logs(source, &mut index, &generations, sink)?;
    let mut report = index.report;
    report.logs.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(report)
}

/// The first pass: each record's log, ID, timestamp, hash and place.
fn index_records<R: Read + Seek>(
    source: &mut R,
    settings: &ParserSettings,
    source_of: &dyn Fn(u64) -> RecordSource,
    index: &mut Index,
) -> Result<(), RebuildError> {
    // The parser reads from where the source is.
    source
        .seek(SeekFrom::Start(0))
        .map_err(|source| RebuildError::Read {
            chunk: 0,
            offset: 0,
            source,
        })?;
    let mut parser = EvtxParser::from_read_seek(&mut *source)?.with_configuration(settings.clone());
    let settings = Arc::new(settings.clone());
    for chunk in parser.chunks() {
        let mut chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                log::warn!("rebuild: a chunk is left out: {err}");
                index.report.unreadable_chunks += 1;
                continue;
            }
        };
        let number = chunk.number.unwrap_or_default();
        let chunk_source = source_of(number);
        let mut parsed = match chunk.parse(settings.clone()) {
            Ok(parsed) => parsed,
            Err(err) => {
                log::warn!("rebuild: chunk {number} is left out: {err}");
                index.report.unreadable_chunks += 1;
                continue;
            }
        };
        let data = parsed.data;
        let mut defs = HashMap::new();
        // The records that the parser gives: those whose BinXML it reads.
        for raw in parsed.iter() {
            let raw = match raw {
                Ok(raw) => raw,
                Err(err) => {
                    log::warn!("rebuild: a record of chunk {number} is left out: {err}");
                    index.report.unreadable_records += 1;
                    continue;
                }
            };
            let start = raw.binxml_offset as usize;
            let len = raw.binxml_size as usize;
            let (Ok(binxml_offset), Ok(binxml_len), Some(filetime)) = (
                u16::try_from(start),
                u16::try_from(len),
                bytes::read_u64_le(data, start - EVTX_RECORD_HEADER_SIZE + 16),
            ) else {
                index.report.not_rewritten += 1;
                continue;
            };
            let body = match read_record_body(data, start, len, &mut defs, &mut index.templates) {
                Ok(body) => body,
                Err(err) => {
                    log::warn!(
                        "rebuild: record {} in chunk {number} at offset {} is left out: {err}",
                        raw.event_record_id,
                        start - EVTX_RECORD_HEADER_SIZE
                    );
                    index.report.not_rewritten += 1;
                    continue;
                }
            };
            let log = match log_name(&body, &index.templates.list) {
                Some(name) => match index.by_name.get(&name) {
                    Some(&log) => log,
                    None if index.logs.len() < MAX_LOGS => {
                        let log = index.logs.len() as u32;
                        index.by_name.insert(name.clone(), log);
                        index.logs.push(name);
                        log
                    }
                    None => UNKNOWN,
                },
                None => UNKNOWN,
            };
            let mut hasher = DefaultHasher::new();
            content_hash(&body, &index.templates, &mut hasher);
            raw.event_record_id.hash(&mut hasher);
            filetime.hash(&mut hasher);
            index.entries.push(Entry {
                log,
                generation: LEFT_OUT,
                id: raw.event_record_id,
                filetime,
                hash: hasher.finish(),
                chunk: number,
                binxml_offset,
                binxml_len,
                source: if raw.recovered {
                    RecordSource::Slack
                } else {
                    chunk_source
                },
            });
        }
    }
    Ok(())
}

/// The `Computer` and `Channel` of a record's `System` element, if it has both.
fn log_name(body: &[Tok], templates: &[Template]) -> Option<LogName> {
    let mut walk = NameWalk::default();
    walk.toks(body, &[], templates, 0);
    let (computer, channel) = (walk.computer?, walk.channel?);
    let text = |units: Vec<u16>| {
        let text = String::from_utf16_lossy(&units);
        text.trim_end_matches('\0').to_string()
    };
    Some(LogName {
        computer: text(computer),
        channel: text(channel),
    })
}

/// Walks a record's BinXML for its `Event/System/Computer` and `Event/System/Channel`.
#[derive(Default)]
struct NameWalk<'t> {
    path: Vec<&'t [u16]>,
    /// Inside an element start tag, among its attributes.
    in_start_tag: bool,
    computer: Option<Vec<u16>>,
    channel: Option<Vec<u16>>,
    /// The text of the element being read, if it is one of them.
    reading: Option<Vec<u16>>,
    done: bool,
}

const EVENT: &[u16] = &[
    b'E' as u16,
    b'v' as u16,
    b'e' as u16,
    b'n' as u16,
    b't' as u16,
];
const SYSTEM: &[u16] = &[
    b'S' as u16,
    b'y' as u16,
    b's' as u16,
    b't' as u16,
    b'e' as u16,
    b'm' as u16,
];
const COMPUTER: &[u16] = &[
    b'C' as u16,
    b'o' as u16,
    b'm' as u16,
    b'p' as u16,
    b'u' as u16,
    b't' as u16,
    b'e' as u16,
    b'r' as u16,
];
const CHANNEL: &[u16] = &[
    b'C' as u16,
    b'h' as u16,
    b'a' as u16,
    b'n' as u16,
    b'n' as u16,
    b'e' as u16,
    b'l' as u16,
];

impl<'t> NameWalk<'t> {
    fn toks(
        &mut self,
        toks: &'t [Tok],
        values: &'t [super::portable::Value],
        templates: &'t [Template],
        depth: usize,
    ) {
        if depth > MAX_BINXML_NESTING {
            return;
        }
        for tok in toks {
            if self.done {
                return;
            }
            match tok {
                Tok::Open { name, .. } => {
                    self.path.push(name);
                    self.in_start_tag = true;
                    if self.path.len() == 3
                        && self.path[0] == EVENT
                        && self.path[1] == SYSTEM
                        && (self.path[2] == COMPUTER || self.path[2] == CHANNEL)
                    {
                        self.reading = Some(Vec::new());
                    }
                }
                Tok::CloseStart => self.in_start_tag = false,
                Tok::CloseEmpty | Tok::CloseElement => {
                    self.in_start_tag = false;
                    self.close();
                }
                Tok::Raw(bytes) => {
                    if !self.in_start_tag
                        && bytes.first().is_some_and(|&token| token & !MORE == VALUE)
                    {
                        let value_type = bytes.get(1).copied().unwrap_or(NULL);
                        self.text(value_type, bytes.get(2..).unwrap_or_default(), true);
                    }
                }
                Tok::Substitution { index, .. } => {
                    let Some(value) = values.get(usize::from(*index)) else {
                        continue;
                    };
                    match &value.data {
                        ValueData::Bytes(bytes) if !self.in_start_tag => {
                            self.text(value.value_type, bytes, false)
                        }
                        ValueData::Bytes(_) => {}
                        ValueData::BinXml(toks) => self.toks(toks, &[], templates, depth + 1),
                    }
                }
                Tok::Instance(instance) => {
                    if let Some(template) = templates.get(instance.template) {
                        self.toks(&template.body, &instance.values, templates, depth + 1);
                    }
                }
                Tok::Named { .. } => {}
            }
        }
    }

    /// Text in the element being read: a value of type `value_type`, counted when `counted`
    /// (a value token's string starts with its count of code units).
    fn text(&mut self, value_type: u8, bytes: &[u8], counted: bool) {
        let Some(text) = self.reading.as_mut() else {
            return;
        };
        match value_type {
            UTF16_STRING => {
                let bytes = if counted {
                    bytes.get(2..).unwrap_or_default()
                } else {
                    bytes
                };
                text.extend(
                    bytes
                        .chunks_exact(2)
                        .map(|unit| u16::from_le_bytes([unit[0], unit[1]])),
                );
            }
            ANSI_STRING => {
                let (decoded, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(bytes);
                text.extend(decoded.encode_utf16());
            }
            _ => {}
        }
        if text.len() > MAX_NAME_LEN {
            // No name that Windows writes: the record's log is not known.
            self.computer = None;
            self.channel = None;
            self.reading = None;
            self.done = true;
        }
    }

    fn close(&mut self) {
        if let Some(text) = self.reading.take() {
            let slot = if self.path.last() == Some(&COMPUTER) {
                &mut self.computer
            } else {
                &mut self.channel
            };
            slot.get_or_insert(text);
            self.done = self.computer.is_some() && self.channel.is_some();
        }
        self.path.pop();
    }
}

/// A generation being built: its last record, and its first record's timestamp.
struct Generation {
    last_id: u64,
    last_filetime: u64,
    first_filetime: u64,
}

/// Drops copies, gives each record its generation (see the [module docs](self)), and sorts
/// the records by log, generation and ID. Gives how many generations each log has, by log
/// index, with the unknown log last.
fn assign_generations(index: &mut Index) -> Vec<usize> {
    let entries = &mut index.entries;
    // The unknown log sorts last.
    entries.sort_unstable_by_key(|e| (e.log, e.id, e.filetime, e.hash, e.source));
    let before = entries.len();
    entries.dedup_by(|later, kept| {
        (later.log, later.id, later.filetime, later.hash)
            == (kept.log, kept.id, kept.filetime, kept.hash)
    });
    index.report.duplicates += (before - entries.len()) as u64;

    let mut counts = vec![0usize; index.logs.len() + 1];
    let mut files = 0usize;
    let mut start = 0;
    while start < entries.len() {
        let log = entries[start].log;
        let end = start + entries[start..].partition_point(|e| e.log == log);
        let mut generations: Vec<Generation> = Vec::new();
        let mut at = start;
        while at < end {
            let id = entries[at].id;
            let group_end = at + entries[at..end].partition_point(|e| e.id == id);
            place_group(
                &mut entries[at..group_end],
                &mut generations,
                &mut files,
                &mut index.report.over_limit,
            );
            at = group_end;
        }
        // Numbered in the order of their first records' timestamps.
        let mut order: Vec<usize> = (0..generations.len()).collect();
        order.sort_by_key(|&g| (generations[g].first_filetime, g));
        let mut number = vec![0u32; generations.len()];
        for (n, &g) in order.iter().enumerate() {
            number[g] = n as u32;
        }
        for entry in &mut entries[start..end] {
            if entry.generation != LEFT_OUT {
                entry.generation = number[entry.generation as usize];
            }
        }
        let slot = if log == UNKNOWN {
            index.logs.len()
        } else {
            log as usize
        };
        counts[slot] = generations.len();
        start = end;
    }
    entries.sort_unstable_by_key(|e| (e.log, e.generation, e.id));
    counts
}

/// Places records of one log with the same ID on generations.
fn place_group(
    group: &mut [Entry],
    generations: &mut Vec<Generation>,
    files: &mut usize,
    over_limit: &mut u64,
) {
    let id = group[0].id;
    // How near a generation is: its last record has the ID before this one, then the nearest
    // timestamp.
    let cost = |generation: &Generation, entry: &Entry| {
        (
            generation.last_id.checked_add(1) != Some(id),
            generation.last_filetime.abs_diff(entry.filetime),
        )
    };
    let mut placed = vec![false; group.len()];
    if group.len() == 1 {
        let entry = &group[0];
        if let Some((g, _)) = generations
            .iter()
            .enumerate()
            .min_by_key(|(_, generation)| cost(generation, entry))
        {
            group[0].generation = g as u32;
            placed[0] = true;
        }
    } else {
        // The nearest pairs first. A group larger than the generations allowed can't be
        // placed whole anyway.
        let mut pairs = Vec::new();
        for (r, entry) in group.iter().enumerate().take(MAX_GENERATIONS) {
            for (g, generation) in generations.iter().enumerate() {
                pairs.push((cost(generation, entry), r, g));
            }
        }
        pairs.sort_unstable();
        let mut taken = vec![false; generations.len()];
        for (_, r, g) in pairs {
            if !placed[r] && !taken[g] {
                placed[r] = true;
                taken[g] = true;
                group[r].generation = g as u32;
            }
        }
    }
    for (r, entry) in group.iter_mut().enumerate() {
        if placed[r] {
            let generation = &mut generations[entry.generation as usize];
            generation.last_id = entry.id;
            generation.last_filetime = entry.filetime;
        } else if generations.len() < MAX_GENERATIONS && *files < MAX_FILES {
            entry.generation = generations.len() as u32;
            generations.push(Generation {
                last_id: entry.id,
                last_filetime: entry.filetime,
                first_filetime: entry.filetime,
            });
            *files += 1;
        } else {
            entry.generation = LEFT_OUT;
            *over_limit += 1;
        }
    }
}

/// A chunk read again, with the templates of its records found so far.
struct CachedChunk {
    number: u64,
    data: Vec<u8>,
    defs: HashMap<u32, Option<usize>>,
}

/// The chunks read again, the most recent first.
struct ChunkCache {
    chunks: Vec<CachedChunk>,
}

impl ChunkCache {
    fn get<R: Read + Seek>(
        &mut self,
        source: &mut R,
        number: u64,
    ) -> Result<&mut CachedChunk, RebuildError> {
        if let Some(at) = self.chunks.iter().position(|chunk| chunk.number == number) {
            let chunk = self.chunks.remove(at);
            self.chunks.insert(0, chunk);
            return Ok(&mut self.chunks[0]);
        }
        let offset = EVTX_FILE_HEADER_SIZE as u64 + number * EVTX_CHUNK_SIZE as u64;
        let read = |source: &mut R| -> io::Result<Vec<u8>> {
            source.seek(SeekFrom::Start(offset))?;
            let mut data = Vec::with_capacity(EVTX_CHUNK_SIZE);
            source
                .by_ref()
                .take(EVTX_CHUNK_SIZE as u64)
                .read_to_end(&mut data)?;
            Ok(data)
        };
        let data = read(source).map_err(|source| RebuildError::Read {
            chunk: number,
            offset,
            source,
        })?;
        self.chunks.truncate(CHUNK_CACHE - 1);
        self.chunks.insert(
            0,
            CachedChunk {
                number,
                data,
                defs: HashMap::new(),
            },
        );
        Ok(&mut self.chunks[0])
    }
}

/// The second pass: each generation of each log written as a file.
fn write_logs<R: Read + Seek, S: LogSink>(
    source: &mut R,
    index: &mut Index,
    generations: &[usize],
    sink: &mut S,
) -> Result<(), RebuildError> {
    let mut cache = ChunkCache { chunks: Vec::new() };
    let mut names = FileNames::default();
    let entries = std::mem::take(&mut index.entries);
    let mut start = 0;
    while start < entries.len() {
        let (log, generation) = (entries[start].log, entries[start].generation);
        let end = start
            + entries[start..].partition_point(|e| (e.log, e.generation) == (log, generation));
        if generation == LEFT_OUT {
            start = end;
            continue;
        }
        let name = (log != UNKNOWN).then(|| index.logs[log as usize].clone());
        let count = match log {
            UNKNOWN => generations[index.logs.len()],
            log => generations[log as usize],
        };
        let mut file = LogFile {
            name,
            generation: generation as usize + 1,
            generations: count,
            part: 1,
        };
        let mut rest = &entries[start..end];
        while !rest.is_empty() {
            let written = write_log(source, &mut cache, index, &mut names, &file, rest, sink)?;
            rest = &rest[written..];
            file.part += 1;
        }
        start = end;
    }
    Ok(())
}

/// Which file is being written.
struct LogFile {
    name: Option<LogName>,
    generation: usize,
    generations: usize,
    part: usize,
}

/// Writes `entries` (of one generation, in the order of their IDs) into one file, as many as
/// fit in it. Gives how many it took.
fn write_log<R: Read + Seek, S: LogSink>(
    source: &mut R,
    cache: &mut ChunkCache,
    index: &mut Index,
    names: &mut FileNames,
    log: &LogFile,
    entries: &[Entry],
    sink: &mut S,
) -> Result<usize, RebuildError> {
    let file_name = names.next(log);
    let write_err = |source| RebuildError::Write {
        file: file_name.clone(),
        source,
    };
    // Created with its first chunk: a log whose records all are too large has no file.
    let mut file: Option<S::File> = None;
    let mut write_chunk = |file: &mut Option<S::File>, chunk: Vec<u8>| -> io::Result<()> {
        if file.is_none() {
            let mut created = sink.create(&file_name)?;
            // The file header, once the chunks are known.
            created.write_all(&[0; EVTX_FILE_HEADER_SIZE])?;
            *file = Some(created);
        }
        file.as_mut().expect("just created").write_all(&chunk)
    };
    let mut writer = ChunkWriter::new();
    let mut chunks = 0u64;
    let mut written = 0u64;
    let mut first: Option<RecordPoint> = None;
    let mut last: Option<RecordPoint> = None;
    let mut missing = Vec::new();
    let mut sources = SourceCounts::default();
    let mut too_large = 0;
    let mut taken = 0;
    for entry in entries {
        let chunk = cache.get(source, entry.chunk)?;
        let body = read_record_body(
            &chunk.data,
            usize::from(entry.binxml_offset),
            usize::from(entry.binxml_len),
            &mut chunk.defs,
            &mut index.templates,
        );
        taken += 1;
        let Ok(body) = body else {
            // The first pass read it: the source changed since.
            log::warn!(
                "rebuild: record {} in chunk {} can no longer be read",
                entry.id,
                entry.chunk
            );
            index.report.not_rewritten += 1;
            continue;
        };
        let record = RecordToWrite {
            event_record_id: entry.id,
            filetime: entry.filetime,
            body: &body,
        };
        if writer.add(&record, &index.templates.list).is_none() {
            if writer.is_empty() {
                log::warn!(
                    "rebuild: record {} in chunk {} does not fit in a chunk with its templates",
                    entry.id,
                    entry.chunk
                );
                too_large += 1;
                continue;
            }
            if chunks + 1 == MAX_CHUNKS {
                // The file is full: the record goes in the next part.
                taken -= 1;
                break;
            }
            let full = std::mem::replace(&mut writer, ChunkWriter::new());
            let number = written + 1;
            written += full.records();
            write_chunk(&mut file, full.finish_numbered(number)).map_err(write_err)?;
            chunks += 1;
            if writer.add(&record, &index.templates.list).is_none() {
                too_large += 1;
                continue;
            }
        }
        let point = RecordPoint {
            event_record_id: entry.id,
            timestamp: filetime_to_timestamp(entry.filetime).unwrap_or(Timestamp::UNIX_EPOCH),
        };
        if let Some(previous) = last
            && entry.id > previous.event_record_id + 1
        {
            missing.push(MissingRange {
                first_id: previous.event_record_id + 1,
                last_id: entry.id - 1,
                previous,
                next: point,
            });
        }
        first.get_or_insert(point);
        last = Some(point);
        sources.add(entry.source);
    }
    if !writer.is_empty() {
        let number = written + 1;
        written += writer.records();
        write_chunk(&mut file, writer.finish_numbered(number)).map_err(write_err)?;
        chunks += 1;
    }
    index.report.too_large += too_large;
    let (Some(mut file), Some(first), Some(last)) = (file, first, last) else {
        // Nothing fit: no file. (An empty one is a valid log, but says nothing.)
        names.forget(&file_name);
        return Ok(taken);
    };
    let header = file_header(
        chunks as usize,
        last.event_record_id.saturating_add(1),
        false,
    );
    file.seek(SeekFrom::Start(0)).map_err(write_err)?;
    file.write_all(&header).map_err(write_err)?;
    sink.finish(&file_name, file).map_err(write_err)?;
    index.report.logs.push(RebuiltLog {
        file_name,
        log: log.name.clone(),
        generation: log.generation,
        generations: log.generations,
        part: log.part,
        records: written,
        chunks,
        first,
        last,
        missing,
        sources,
        too_large,
    });
    Ok(taken)
}

/// The file names given so far, to give none twice. Compared without case, as Windows and
/// macOS compare them.
#[derive(Default)]
struct FileNames {
    used: HashSet<String>,
}

impl FileNames {
    fn next(&mut self, log: &LogFile) -> String {
        let mut stem = match &log.name {
            Some(name) => format!(
                "{}_{}",
                name_part(&name.channel, MAX_CHANNEL_PART),
                name_part(&name.computer, MAX_COMPUTER_PART)
            ),
            None => UNKNOWN_LOG.to_string(),
        };
        if log.generations > 1 {
            stem.push_str(&format!("_gen{}", log.generation));
        }
        if log.part > 1 {
            stem.push_str(&format!("_part{}", log.part));
        }
        let mut name = format!("{stem}.evtx");
        let mut n = 2;
        while !self.used.insert(name.to_lowercase()) {
            name = format!("{stem}~{n}.evtx");
            n += 1;
        }
        name
    }

    /// A name given that no file got.
    fn forget(&mut self, name: &str) {
        self.used.remove(&name.to_lowercase());
    }
}

/// A part of a file name made from `text`, of at most `max` bytes: `/` is `%4`, as Windows
/// names its logs, and each character that a file system could take for something else is `_`.
fn name_part(text: &str, max: usize) -> String {
    let mut part = String::new();
    for c in text.chars() {
        let piece = match c {
            '/' => "%4".to_string(),
            c if c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ' | '(' | ')' | '@') => {
                c.to_string()
            }
            _ => "_".to_string(),
        };
        if part.len() + piece.len() > max {
            break;
        }
        part.push_str(&piece);
    }
    // Not `.` or `..`, nor hidden; nor ending in a dot or a space, which Windows drops.
    if part.starts_with('.') {
        part.replace_range(..1, "_");
    }
    while part.ends_with(['.', ' ']) {
        part.pop();
        part.push('_');
    }
    if part.is_empty() {
        part.push('_');
    }
    // A name that Windows reserves for a device, with any extension.
    let base = part.split('.').next().unwrap_or_default().trim_end();
    let reserved = matches!(
        base.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || (base.len() == 4
        && ["COM", "LPT"].iter().any(|prefix| {
            base.get(..3)
                .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        })
        && base[3..]
            .chars()
            .all(|c| c.is_ascii_digit() || "¹²³".contains(c)));
    if reserved {
        part.insert(0, '_');
    }
    part
}

/// Whether `name` is one file name that stays in the directory it is joined to on any system.
fn is_safe_file_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && Path::new(name).components().count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names_are_safe() {
        for (text, expected) in [
            ("Security", "Security"),
            (
                "Microsoft-Windows-Sysmon/Operational",
                "Microsoft-Windows-Sysmon%4Operational",
            ),
            ("..\\..\\x", "_._.._x"),
            ("../../etc/passwd", "_.%4..%4etc%4passwd"),
            ("CON", "_CON"),
            ("com1", "_com1"),
            ("nul.txt", "_nul.txt"),
            ("a\0b", "a_b"),
            ("", "_"),
            ("trailing. ", "trailing._"),
            ("C:\\x", "C__x"),
        ] {
            let part = name_part(text, 128);
            assert_eq!(part, expected, "{text:?}");
            assert!(is_safe_file_name(&format!("{part}.evtx")), "{part}");
        }
        let long = "x".repeat(10_000);
        assert_eq!(name_part(&long, 128).len(), 128);
        let wide = "\u{10348}".repeat(1000);
        assert!(name_part(&wide, 128).len() <= 128);
    }

    #[test]
    fn file_names_differ_without_case() {
        let mut names = FileNames::default();
        let log = |computer: &str| LogFile {
            name: Some(LogName {
                computer: computer.to_string(),
                channel: "Security".to_string(),
            }),
            generation: 1,
            generations: 1,
            part: 1,
        };
        assert_eq!(names.next(&log("PC")), "Security_PC.evtx");
        assert_eq!(names.next(&log("pc")), "Security_pc~2.evtx");
        assert_eq!(names.next(&log("P/C")), "Security_P%4C.evtx");
    }
}
