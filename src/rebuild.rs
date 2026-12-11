//! Rebuilding logs: the records of an EVTX file or of a carve, written back as EVTX files, one
//! for each log, with a report of the record IDs that are missing from each.
//!
//! A carve ([`CarvedEvtx`](crate::carve::CarvedEvtx)) gives the records of every log that the
//! source held, mixed, in the order found.
//! [`CarvedEvtx::rebuild`](crate::carve::CarvedEvtx::rebuild) sorts them into the logs that
//! they came from and writes each log as an EVTX file that Event Viewer and other EVTX tools
//! open. [`rebuild`] does the same for any EVTX file, such as a damaged one: its records come
//! out as clean logs.
//!
//! The records written are the ones that the parser gives with the same
//! [`ParserSettings`]: what `evtx_dump` prints, and no other. Each one renders as it did where
//! it was found.
//!
//! # Which log a record belongs to
//!
//! A record's log is named by the `Computer` and `Channel` elements of its `System` element,
//! as the parser renders them: a channel is one log on one computer, and a log file holds one
//! channel. A record whose `System` element does not name both as text (its template was not
//! found, so that it has none, or one of them holds an element) goes to a log of its own for
//! such records, named `unknown-log.evtx`. A computer that was renamed names its records by its
//! new name from then on: one log file comes out as two, whose record IDs follow on from each
//! other.
//!
//! One channel's records can still come from more than one log file: a log that was cleared
//! starts its record IDs at 1 again, and a log can be archived and a new one started. Such
//! *generations* of a log have record IDs in common. They are told apart as follows:
//!
//! - Two records of a log with the same ID and timestamp that render the same are one record,
//!   found twice (in a volume shadow copy, a backup, or a chunk's slack). Their renderings are
//!   compared by a 128-bit SipHash under a key chosen for each run, which whoever wrote the
//!   source can't know to make two that differ match. It is written once,
//!   from the most certain place it was found (a whole chunk, then a compressed chunk, then a
//!   chunk's slack, then a record outside every chunk; of copies in the same kind of place,
//!   the first chunk). [`RebuildReport::duplicates`] counts the copies dropped.
//! - The records of a log are taken in the order of their IDs. Each one goes on a generation
//!   whose last record has a lower ID: the one whose last record has the ID just before its own,
//!   if any, else the one whose last record's timestamp is the nearest to its own. When records
//!   with the same ID differ, each goes on another generation, in the order of how near their
//!   timestamps are to those of the generations' last records; one that is left starts a
//!   generation of its own.
//! - Each generation is a file. They are numbered in the order of their first records'
//!   timestamps: `<channel>_<computer>_gen1.evtx` is the oldest. A generation none of whose
//!   records can be written has no file and no number
//!   ([`RebuildReport::generations_not_written`]).
//! - When two logs would have the same file name (compared without case), the second's files
//!   all get `~2` after its channel and computer, before `_gen` and `_part`; and no file of a
//!   log is named as one of another log's could be.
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
//! - A record that can't be written so that it renders the same is left out and counted in
//!   [`RebuildReport::not_rewritten`]: one whose template only the parser's WEVT cache gives
//!   (`ParserSettings::wevt_cache`), as the rebuild writes the templates that the chunks hold;
//!   one with a BinXML value whose names can't be read, which names things by their place in
//!   its own chunk.
//!
//! # Limits
//!
//! The rebuild holds an index of the records in memory (56 bytes for each) and up to 512
//! chunks of the source (32 MiB); not the records. It reads the source twice: once to index
//! the records, as the parser reads them (on its threads), and once to write each log, from
//! the chunks where its records are. The templates and names that it reads to write a chunk
//! are kept only while that chunk is written, each name once. A log of more than 65,535 chunks
//! (4 GiB) is written in parts (`_part2.evtx` on).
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
//! use evtx::rebuild::DirectorySink;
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

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::binxml::compiled::ChunkBudget;
use crate::binxml::ir::{RecordContent, ValidatedValue};
use crate::binxml::value_variant::BinXmlValue;
use crate::carve::file_header;
use crate::carve::portable::{
    ChunkWriter, Fail, Names, Packed, RecordToWrite, Request, Space, Template, Templates, Tok,
    heap_size, read_chunk_template, read_stream,
};
use crate::err::{ChunkError, EvtxError};
use crate::evtx_parser::read_chunk_bytes;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EvtxRecord};
use crate::model::ir::{Element, IrTree, Node};
use crate::mta::{Source, source, text};
use crate::utils::bytes;
use crate::utils::windows::filetime_to_timestamp;
use crate::{EvtxChunk, EvtxParser, ParserSettings, Timestamp};

/// The name of the file of records whose log is not known.
const UNKNOWN_LOG: &str = "unknown-log";
/// How many logs are told apart; the records of further logs go to [`UNKNOWN_LOG`].
const MAX_LOGS: usize = 4096;
/// How many generations one log may have.
const MAX_GENERATIONS: usize = 128;
/// How many generations all logs may have, which is how many files are written but for parts.
const MAX_FILES: usize = 16384;
/// The most chunks that a file header can count.
const MAX_CHUNKS: u64 = u16::MAX as u64;
/// How many chunks of the source are kept when the logs are written: 32 MiB.
const CHUNK_CACHE: usize = 512;
/// What the templates and names read for one chunk being written may take, in bytes, before
/// the chunk is written as it is. One chunk's records need far less: this bounds what records
/// that could not be written leave behind.
const MAX_CHUNK_CONTEXT: usize = 16 << 20;
/// A `Computer` or `Channel` longer than this, in characters, is no name that Windows writes:
/// the record's log is taken to be unknown.
const MAX_NAME_LEN: usize = 1024;
/// How long a part of a file name may be, in bytes: file systems take 255.
const MAX_COMPUTER_PART: usize = 64;
const MAX_CHANNEL_PART: usize = 128;

/// Where a record that went into a rebuilt log was found. Of copies of one record, the one
/// found in the first of these places is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum RecordSource {
    /// In a chunk, as it is in the source (or in an EVTX file).
    Chunk,
    /// In a chunk decoded from NTFS-compressed data.
    CompressedChunk,
    /// In the slack of a chunk, past its records (`ParserSettings::recover_records`).
    Slack,
    /// Outside every chunk (see [`CarvedEvtx::lone_records`](crate::carve::CarvedEvtx::lone_records)).
    LoneRecord,
}

/// How many of a log's records were found in each kind of place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceCounts {
    /// In a chunk, as it is in the source (or in the EVTX file rebuilt).
    pub chunk: u64,
    /// In a chunk decoded from NTFS-compressed data.
    pub compressed_chunk: u64,
    /// In the slack of a chunk, past its records (with `ParserSettings::recover_records`).
    pub slack: u64,
    /// Outside every chunk that a carve found
    /// (see [`CarvedEvtx::lone_records`](crate::carve::CarvedEvtx::lone_records)).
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
    /// Its event record ID.
    pub event_record_id: u64,
    /// When it was written, from its record header.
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
    /// The record before them: they were written after its timestamp. For the first range of
    /// a file's second part on, it is the last record of the part before.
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
    /// The text of the `Computer` element.
    pub computer: String,
    /// The text of the `Channel` element.
    pub channel: String,
}

/// One file that a rebuild wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuiltLog {
    /// Its name, which is safe on any file system.
    pub file_name: String,
    /// The log of its records, or `None` for the records whose log is not known.
    pub log: Option<LogName>,
    /// Which generation of the log it holds, from 1 (see the [module docs](self)).
    pub generation: usize,
    /// How many generations of the log have files: as many files, but for parts. A generation
    /// none of whose records could be written has none, and is counted in
    /// [`RebuildReport::generations_not_written`].
    pub generations: usize,
    /// Which part of the generation it is, from 1: a generation of more than 65,535 chunks is
    /// written in parts.
    pub part: usize,
    /// How many records it holds.
    pub records: u64,
    /// How many chunks it holds them in.
    pub chunks: u64,
    /// Its first record, by ID.
    pub first: RecordPoint,
    /// Its last record, by ID.
    pub last: RecordPoint,
    /// The record IDs missing between its first and its last, and, in a part after the first,
    /// between the last record of the part before and its first. For the records whose log is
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

/// What a rebuild wrote, and what it left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuildReport {
    /// The files written, by name.
    pub logs: Vec<RebuiltLog>,
    /// Copies of a record that were dropped.
    pub duplicates: u64,
    /// Chunks that the parser could not read: their records are not in any file.
    pub unreadable_chunks: u64,
    /// Records that the parser could not read or render.
    pub unreadable_records: u64,
    /// Records that could not be written so that they render the same: a name, a template
    /// definition or a BinXML value that they use can't be read to be written again.
    pub not_rewritten: u64,
    /// Records too large for a chunk with their names and template definitions.
    pub too_large: u64,
    /// Records left out because their log had too many generations, or all logs too many files.
    pub over_limit: u64,
    /// Generations of a log none of whose records could be written (each counted in
    /// [`not_rewritten`](Self::not_rewritten) or [`too_large`](Self::too_large)): they have no
    /// file, and no number among the log's generations.
    pub generations_not_written: u64,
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
            "generations_not_written": self.generations_not_written,
        })
    }
}

/// Why a rebuild stopped.
#[derive(Debug, thiserror::Error)]
pub enum RebuildError {
    /// The source could not be read as EVTX data at all.
    #[error("failed to read the EVTX data to rebuild")]
    Parse(#[from] EvtxError),
    /// A chunk that the first pass read could not be read again to be written.
    #[error("failed to read chunk {chunk} again")]
    Read {
        /// The chunk's number in the file.
        chunk: u64,
        #[source]
        source: ChunkError,
    },
    /// The sink could not create or write a file.
    #[error("failed to write the rebuilt log `{file}`")]
    Write {
        /// The file's name.
        file: String,
        #[source]
        source: io::Error,
    },
}

/// Where rebuilt logs are written: [`DirectorySink`] into a directory, [`MemorySink`] into
/// memory.
pub trait LogSink {
    /// A file being written: the rebuild writes its chunks in order, then its header at its
    /// start.
    type File: Write + Seek;
    /// A new, empty file called `file_name`, which is one safe file name.
    fn create(&mut self, file_name: &str) -> io::Result<Self::File>;
    /// The file is written.
    fn finish(&mut self, file_name: &str, file: Self::File) -> io::Result<()>;
    /// The file could not be written whole, as the rebuild stopped on an error: it is not a
    /// log, and is not to be kept. It is dropped unless the sink does more.
    fn abort(&mut self, file_name: &str, file: Self::File) -> io::Result<()> {
        let _ = file_name;
        drop(file);
        Ok(())
    }
}

/// Writes rebuilt logs into a directory. It refuses to replace a file that is there, unless
/// told to with [`overwrite`](Self::overwrite).
///
/// A file is written as `<name>.partial`, and gets its name only once it is whole: a rebuild
/// that stops on an error removes the one it was writing, and one that is killed leaves it as
/// `.partial`, not as a log.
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

    /// Fails when `path` is there and is not to be replaced.
    fn refuse_to_replace(&self, path: &Path) -> io::Result<()> {
        if !self.overwrite && std::fs::symlink_metadata(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is there already", path.display()),
            ));
        }
        Ok(())
    }
}

/// Where the file that goes to `path` is written until it is whole.
fn partial(path: &Path) -> PathBuf {
    let mut partial = path.as_os_str().to_owned();
    partial.push(".partial");
    PathBuf::from(partial)
}

impl LogSink for DirectorySink {
    type File = File;

    fn create(&mut self, file_name: &str) -> io::Result<File> {
        // The names come from `FileNames`; this is a second check that one can't leave the
        // directory.
        if !is_safe_file_name(file_name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{file_name}` is not a safe file name"),
            ));
        }
        let path = self.dir.join(file_name);
        self.refuse_to_replace(&path)?;
        let mut options = File::options();
        options.write(true);
        if self.overwrite {
            options.create(true).truncate(true);
        } else {
            options.create_new(true);
        }
        options.open(partial(&path))
    }

    fn finish(&mut self, file_name: &str, mut file: File) -> io::Result<()> {
        let path = self.dir.join(file_name);
        let written = file
            .flush()
            .and_then(|_| file.sync_all())
            .and_then(|_| self.refuse_to_replace(&path));
        drop(file);
        if let Err(err) = written.and_then(|_| std::fs::rename(partial(&path), &path)) {
            let _ = std::fs::remove_file(partial(&path));
            return Err(err);
        }
        Ok(())
    }

    fn abort(&mut self, file_name: &str, file: File) -> io::Result<()> {
        drop(file);
        std::fs::remove_file(partial(&self.dir.join(file_name)))
    }
}

/// Keeps rebuilt logs in memory, by name, in the order written.
#[derive(Debug, Clone, Default)]
pub struct MemorySink {
    /// Each file written: its name and its bytes.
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

/// Writes the records of an EVTX file (or of anything that reads as one) as EVTX files, one for
/// each log, in their order, without copies (see the [module docs](self)). `settings` say
/// which records to take, as they say which the parser gives: with `recover_records`, those in
/// the chunks' slack too, and with `validate_checksums`, none of a chunk whose CRC32s do not
/// match.
///
/// For a clean log this writes one file with the same records. For a damaged one it writes the
/// records that can be read, in clean chunks with CRC32s that match.
///
/// ```no_run
/// use evtx::ParserSettings;
/// use evtx::rebuild::{MemorySink, rebuild};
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

/// Rebuilds the logs of `source`, whose chunk `n` holds records found where `source_of(n)`
/// says.
pub(crate) fn rebuild_with<R: Read + Seek, S: LogSink>(
    source: &mut R,
    settings: &ParserSettings,
    source_of: &dyn Fn(u64) -> RecordSource,
    sink: &mut S,
) -> Result<RebuildReport, RebuildError> {
    rebuild_in_parts(source, settings, source_of, sink, LIMITS)
}

/// [`rebuild_with`], within `limits`.
fn rebuild_in_parts<R: Read + Seek, S: LogSink>(
    source: &mut R,
    settings: &ParserSettings,
    source_of: &dyn Fn(u64) -> RecordSource,
    sink: &mut S,
    limits: Limits,
) -> Result<RebuildReport, RebuildError> {
    let mut index = Index::default();
    index_records(source, settings, source_of, &mut index)?;
    assign_generations(&mut index);
    write_logs(source, &mut index, sink, limits)?;
    let mut report = index.report;
    report.logs.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(report)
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
    /// What it renders, hashed (see [`RenderHash`]): copies have the same.
    hash: RenderHash,
    /// The chunk it is in, by number in the file, and where its BinXML is in it.
    chunk: u64,
    binxml_offset: u16,
    binxml_len: u16,
    source: RecordSource,
}

const UNKNOWN: u32 = u32::MAX;
const LEFT_OUT: u32 = u32::MAX;

/// What the first pass gathers.
#[derive(Default)]
struct Index {
    entries: Vec<Entry>,
    logs: Vec<LogName>,
    by_name: HashMap<LogName, u32>,
    report: RebuildReport,
}

impl Index {
    /// The index of the log called `name`, or `UNKNOWN` once there are too many.
    fn log(&mut self, name: LogName) -> u32 {
        if let Some(&log) = self.by_name.get(&name) {
            return log;
        }
        if self.logs.len() == MAX_LOGS {
            return UNKNOWN;
        }
        let log = self.logs.len() as u32;
        self.by_name.insert(name.clone(), log);
        self.logs.push(name);
        log
    }
}

/// A record's rendered XML, hashed with SipHash under a key chosen for each run, twice (each
/// time after another byte): 128 bits. Records of a log with the same ID and timestamp whose
/// hashes are the same are taken for copies of one record, without their XML compared: two
/// that differ hash the same with a chance of about 2^-128, and whoever wrote the source could
/// not know the key to make two hash the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RenderHash([u64; 2]);

impl RenderHash {
    fn of(key: &std::hash::RandomState, xml: &[u8]) -> Self {
        RenderHash([0u8, 1].map(|domain| {
            let mut hasher = key.build_hasher();
            hasher.write_u8(domain);
            hasher.write(xml);
            hasher.finish()
        }))
    }
}

/// A record of one chunk that the first pass found.
struct Found {
    id: u64,
    filetime: u64,
    hash: RenderHash,
    binxml_offset: u16,
    binxml_len: u16,
    recovered: bool,
    /// Its log, by index in [`ChunkIndex::names`], or `UNKNOWN`.
    name: u32,
}

/// What the first pass found in one chunk, on the parser's threads.
struct ChunkIndex {
    number: u64,
    records: Vec<Found>,
    /// The logs that its records name, each once.
    names: Vec<LogName>,
    /// Records that the parser could not read or render.
    unreadable: u64,
    /// Records whose BinXML is not where a chunk can hold it.
    not_rewritten: u64,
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
        .map_err(|err| RebuildError::Parse(err.into()))?;
    let mut parser = EvtxParser::from_read_seek(&mut *source)?.with_configuration(settings.clone());
    // One key for every thread, so that copies hash the same; another for each run.
    let key = std::hash::RandomState::new();
    for chunk in parser.chunk_pipeline(Err, move |chunk| Ok(index_chunk(chunk, &key))) {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                log::warn!("rebuild: a chunk is left out: {err}");
                index.report.unreadable_chunks += 1;
                continue;
            }
        };
        index.report.unreadable_records += chunk.unreadable;
        index.report.not_rewritten += chunk.not_rewritten;
        let logs: Vec<u32> = chunk
            .names
            .into_iter()
            .map(|name| index.log(name))
            .collect();
        let chunk_source = source_of(chunk.number);
        for found in chunk.records {
            index.entries.push(Entry {
                log: logs.get(found.name as usize).copied().unwrap_or(UNKNOWN),
                generation: LEFT_OUT,
                id: found.id,
                filetime: found.filetime,
                hash: found.hash,
                chunk: chunk.number,
                binxml_offset: found.binxml_offset,
                binxml_len: found.binxml_len,
                source: if found.recovered {
                    RecordSource::Slack
                } else {
                    chunk_source
                },
            });
        }
    }
    Ok(())
}

/// Indexes the records of `chunk` that the parser gives, as it prints them: a record carved
/// from the chunk's slack that does not render is noise, and is not counted, and records are
/// looked for again inside it.
fn index_chunk(chunk: &mut EvtxChunk<'_>, key: &std::hash::RandomState) -> ChunkIndex {
    let number = chunk.number.unwrap_or_default();
    let data = chunk.data;
    let mut index = ChunkIndex {
        number,
        records: Vec::new(),
        names: Vec::new(),
        unreadable: 0,
        not_rewritten: 0,
    };
    let mut names: HashMap<LogName, u32> = HashMap::new();
    let mut xml = Vec::new();
    // The trees built to find log names: within a budget of their own, as the parser does not
    // build them when it prints the records.
    let naming = ChunkBudget::default();
    let mut records = chunk.iter();
    while let Some(record) = records.next() {
        let record = match record {
            Ok(record) => record,
            Err(err) => {
                log::warn!("rebuild: a record of chunk {number} is left out: {err}");
                index.unreadable += 1;
                continue;
            }
        };
        xml.clear();
        if let Err(err) = record.render_into(false, &mut xml) {
            if record.recovered {
                records.skip_noise(&record);
            } else {
                log::warn!(
                    "rebuild: record {} of chunk {number} is left out: {err}",
                    record.event_record_id
                );
                index.unreadable += 1;
            }
            continue;
        }
        let start = record.binxml_offset as usize;
        // The record header's timestamp, as it is written.
        let filetime = start
            .checked_sub(EVTX_RECORD_HEADER_SIZE - 16)
            .and_then(|at| bytes::read_u64_le(data, at));
        let (Ok(binxml_offset), Ok(binxml_len), Some(filetime)) = (
            u16::try_from(start),
            u16::try_from(record.binxml_size),
            filetime,
        ) else {
            index.not_rewritten += 1;
            continue;
        };
        let name = match log_name(&record, &naming) {
            Some(name) => {
                let next = index.names.len() as u32;
                *names.entry(name).or_insert_with_key(|name| {
                    index.names.push(name.clone());
                    next
                })
            }
            None => UNKNOWN,
        };
        index.records.push(Found {
            id: record.event_record_id,
            filetime,
            hash: RenderHash::of(key, &xml),
            binxml_offset,
            binxml_len,
            recovered: record.recovered,
            name,
        });
    }
    index
}

/// A `Computer` or `Channel` element, as far as the record's template shows it.
enum Field {
    Text(String),
    /// It is not there, or holds more than text: the record names no log.
    Absent,
    /// Only the record's tree shows it.
    NeedsTree,
}

/// The `Computer` and `Channel` of a record's `System` element, as the parser renders them,
/// if it names both as text.
fn log_name(record: &EvtxRecord<'_>, naming: &ChunkBudget) -> Option<LogName> {
    let from_template = match &record.content {
        RecordContent::Tree(tree) => log_name_in(tree, &[]),
        RecordContent::Template(content) => {
            log_name_in(&content.root.template, &content.root.values)
        }
    };
    let fields = match from_template {
        Some(fields) => fields,
        None => record
            .with_tree(naming, |tree| log_name_in(tree, &[]))
            .ok()
            .flatten()?,
    };
    let (Field::Text(computer), Field::Text(channel)) = fields else {
        return None;
    };
    (computer.chars().count() <= MAX_NAME_LEN && channel.chars().count() <= MAX_NAME_LEN)
        .then_some(LogName { computer, channel })
}

/// The `Computer` and `Channel` fields of `tree`, a record's or a template's whose
/// substitutions are `values`; `None` when only the record's tree shows them.
fn log_name_in(tree: &IrTree<'_>, values: &[ValidatedValue<'_>]) -> Option<(Field, Field)> {
    let absent = Some((Field::Absent, Field::Absent));
    let root = tree.root_element();
    if root.name.as_str() != "Event" {
        return absent;
    }
    // A substitution beside `System` could put another before it.
    let system = match child(tree, root, "System") {
        Children::Found(system) => system,
        Children::None => return absent,
        Children::Placeholder => return None,
    };
    let named = |name| match child(tree, system, name) {
        Children::Found(element) => field(element, values),
        Children::None => Field::Absent,
        Children::Placeholder => Field::NeedsTree,
    };
    let fields = (named("Computer"), named("Channel"));
    match fields {
        (Field::NeedsTree, _) | (_, Field::NeedsTree) => None,
        fields => Some(fields),
    }
}

/// What [`child`] found.
enum Children<'t, 'a> {
    Found(&'t Element<'a>),
    None,
    /// A substitution among the children could be one.
    Placeholder,
}

/// The first child element of `parent` called `name`. A substitution after it can't come
/// first; one before it can.
fn child<'t, 'a>(tree: &'t IrTree<'a>, parent: &Element<'a>, name: &str) -> Children<'t, 'a> {
    for node in &parent.children {
        match node {
            Node::Placeholder(_) => return Children::Placeholder,
            Node::Element(id) => {
                let element = tree.element(*id);
                if element.name.as_str() == name {
                    return Children::Found(element);
                }
            }
            _ => {}
        }
    }
    Children::None
}

/// The text of `element`, whose substitutions are `values`.
fn field(element: &Element<'_>, values: &[ValidatedValue<'_>]) -> Field {
    let value = |id: u16| values.get(usize::from(id));
    // An element that depends on an empty value is not rendered (MS-EVEN6 2.2.12).
    if let Some(dependency) = element.dependency {
        match value(dependency) {
            Some(ValidatedValue::Scalar(BinXmlValue::NullType)) => return Field::Absent,
            Some(ValidatedValue::Scalar(_)) => {}
            _ => return Field::NeedsTree,
        }
    }
    if element
        .children
        .iter()
        .any(|node| matches!(node, Node::Element(_)))
    {
        return Field::Absent;
    }
    match source(&element.children, |nodes| text(nodes).into_owned()) {
        Some(Source::Literal(text)) => Field::Text(text),
        Some(Source::Substitution(id)) => match value(id) {
            Some(ValidatedValue::Scalar(value)) => {
                Field::Text(text(&[Node::Value(value.clone())]).into_owned())
            }
            _ => Field::NeedsTree,
        },
        None => Field::NeedsTree,
    }
}

/// A generation being built: its last record, and its first record's timestamp.
struct Generation {
    last_id: u64,
    last_filetime: u64,
    first_filetime: u64,
}

/// Drops copies, gives each record its generation (see the [module docs](self)), and sorts
/// the records by log, generation and ID.
fn assign_generations(index: &mut Index) {
    let entries = &mut index.entries;
    // The unknown log sorts last. Of copies, the one from the most certain place is first,
    // then the one in the first chunk, so that the records kept of a log come from as few
    // chunks as they can.
    entries.sort_unstable_by_key(|e| {
        (
            e.log,
            e.id,
            e.filetime,
            e.hash,
            e.source,
            e.chunk,
            e.binxml_offset,
        )
    });
    let before = entries.len();
    entries.dedup_by(|later, kept| {
        (later.log, later.id, later.filetime, later.hash)
            == (kept.log, kept.id, kept.filetime, kept.hash)
    });
    index.report.duplicates += (before - entries.len()) as u64;

    let mut files = 0usize;
    for log in entries.chunk_by_mut(|a, b| a.log == b.log) {
        let mut generations: Vec<Generation> = Vec::new();
        for group in log.chunk_by_mut(|a, b| a.id == b.id) {
            place_group(
                group,
                &mut generations,
                &mut files,
                &mut index.report.over_limit,
            );
        }
        // Numbered in the order of their first records' timestamps.
        let mut order: Vec<usize> = (0..generations.len()).collect();
        order.sort_by_key(|&g| (generations[g].first_filetime, g));
        let mut number = vec![0u32; generations.len()];
        for (n, &g) in order.iter().enumerate() {
            number[g] = n as u32;
        }
        for entry in log.iter_mut().filter(|e| e.generation != LEFT_OUT) {
            entry.generation = number[entry.generation as usize];
        }
    }
    entries.sort_unstable_by_key(|e| (e.log, e.generation, e.id));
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
    // The nearest pairs first. A group larger than the generations allowed can't be placed
    // whole anyway.
    let mut pairs = Vec::new();
    for (r, entry) in group.iter().enumerate().take(MAX_GENERATIONS) {
        for (g, generation) in generations.iter().enumerate() {
            pairs.push((cost(generation, entry), r, g));
        }
    }
    pairs.sort_unstable();
    let mut taken = vec![false; generations.len()];
    for (_, r, g) in pairs {
        if group[r].generation == LEFT_OUT && !taken[g] {
            taken[g] = true;
            group[r].generation = g as u32;
        }
    }
    for entry in group.iter_mut() {
        if entry.generation != LEFT_OUT {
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
            *over_limit += 1;
        }
    }
}

/// The chunks of the source read again, the least recently used replaced first.
#[derive(Default)]
struct ChunkCache {
    slots: Vec<CachedChunk>,
    by_number: HashMap<u64, usize>,
    clock: u64,
}

struct CachedChunk {
    number: u64,
    data: Vec<u8>,
    used: u64,
}

impl ChunkCache {
    fn get<R: Read + Seek>(&mut self, source: &mut R, number: u64) -> Result<&[u8], RebuildError> {
        self.clock += 1;
        if let Some(&at) = self.by_number.get(&number) {
            self.slots[at].used = self.clock;
            return Ok(&self.slots[at].data);
        }
        let data = read_chunk_bytes(source, number).map_err(|source| RebuildError::Read {
            chunk: number,
            source,
        })?;
        let chunk = CachedChunk {
            number,
            data,
            used: self.clock,
        };
        let at = if self.slots.len() < CHUNK_CACHE {
            self.slots.push(chunk);
            self.slots.len() - 1
        } else {
            let (at, _) = self
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, chunk)| chunk.used)
                .expect("a full cache");
            self.by_number.remove(&self.slots[at].number);
            self.slots[at] = chunk;
            at
        };
        self.by_number.insert(number, at);
        Ok(&self.slots[at].data)
    }
}

/// The templates and names of the records of the chunk being written, read from the chunks of
/// the source; each template once, by its contents. They are kept only while that chunk is
/// written: a new chunk reads its records' templates again.
struct ChunkContext {
    templates: Vec<Template>,
    by_hash: HashMap<u64, Vec<usize>>,
    /// The template at each definition offset of each chunk read, `None` when it can't be read.
    defs: HashMap<(u64, u32), Option<usize>>,
    names: Names,
    /// About what the templates kept take in memory, in bytes.
    template_bytes: usize,
    /// What it may take (see [`ChunkContext::size`]): past that, no more templates are read.
    limit: usize,
}

impl ChunkContext {
    fn new(limit: usize) -> Self {
        ChunkContext {
            templates: Vec::new(),
            by_hash: HashMap::new(),
            defs: HashMap::new(),
            names: Names::as_parser_reads(),
            template_bytes: 0,
            limit,
        }
    }

    fn add(&mut self, template: Template) -> usize {
        let hash = ahash::RandomState::with_seeds(1, 2, 3, 4).hash_one(&template);
        let same = self.by_hash.entry(hash).or_default();
        if let Some(&index) = same
            .iter()
            .find(|&&index| self.templates[index] == template)
        {
            return index;
        }
        same.push(self.templates.len());
        self.template_bytes += std::mem::size_of::<Template>()
            + heap_size(&template.body)
            + std::mem::size_of::<usize>();
        self.templates.push(template);
        self.templates.len() - 1
    }

    /// About what it takes in memory, in bytes: its templates, the definition offsets and
    /// template hashes that find them, and its names.
    fn size(&self) -> usize {
        const DEF: usize = std::mem::size_of::<((u64, u32), Option<usize>)>() + 8;
        const HASH: usize = std::mem::size_of::<(u64, Vec<usize>)>() + 8;
        self.template_bytes + self.defs.len() * DEF + self.by_hash.len() * HASH + self.names.bytes()
    }

    fn is_over(&self) -> bool {
        self.size() > self.limit
    }
}

/// Finds the templates of a record of chunk `number` where the chunk has them.
struct RecordTemplates<'a> {
    chunk: &'a [u8],
    number: u64,
    context: &'a mut ChunkContext,
    /// Whether a template could not be read: then the record can't be written.
    failed: bool,
}

impl Templates for RecordTemplates<'_> {
    fn find(&mut self, request: &Request<'_>) -> usize {
        let key = (self.number, request.def_offset);
        let found = match self.context.defs.get(&key) {
            Some(&found) => found,
            // No more: the record is written into a chunk of its own, or not at all.
            None if self.context.is_over() => None,
            None => {
                let template =
                    read_chunk_template(self.chunk, request.def_offset, &mut self.context.names);
                let found = template.ok().map(|template| self.context.add(template));
                self.context.defs.insert(key, found);
                found
            }
        };
        found.unwrap_or_else(|| {
            self.failed = true;
            usize::MAX
        })
    }

    fn names(&mut self) -> &mut Names {
        &mut self.context.names
    }
}

/// Reads the BinXML of `entry`, in `chunk`, with its templates and names in `context`.
fn read_record_body(
    chunk: &[u8],
    entry: &Entry,
    context: &mut ChunkContext,
) -> Result<Vec<Tok>, Fail> {
    let mut templates = RecordTemplates {
        chunk,
        number: entry.chunk,
        context,
        failed: false,
    };
    let start = usize::from(entry.binxml_offset);
    let end = start + usize::from(entry.binxml_len);
    let body = read_stream(Space::Chunk(chunk), start, end, false, &mut templates, 0)?;
    if templates.failed {
        return Err("a template definition can't be read");
    }
    Ok(body)
}

/// How much the second pass may write into one file, and hold while it writes a chunk.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Chunks in a file: past them, a generation goes on in another part.
    chunks: u64,
    /// What the templates and names read for one chunk may take (see [`ChunkContext::size`]).
    context: usize,
}

/// The limits of a rebuild.
const LIMITS: Limits = Limits {
    chunks: MAX_CHUNKS,
    context: MAX_CHUNK_CONTEXT,
};

/// Why records of a generation were not written.
#[derive(Debug, Default)]
struct NotWritten {
    not_rewritten: u64,
    too_large: u64,
}

/// `None` when a record of `entries` can be written, as [`write_log`] writes the first one:
/// it can be read, and fits in a chunk of its own. Else why none can.
fn none_written<R: Read + Seek>(
    source: &mut R,
    cache: &mut ChunkCache,
    entries: &[Entry],
    limits: Limits,
) -> Result<Option<NotWritten>, RebuildError> {
    let mut why = NotWritten::default();
    for entry in entries {
        let mut context = ChunkContext::new(limits.context);
        let chunk = cache.get(source, entry.chunk)?;
        match read_record_body(chunk, entry, &mut context) {
            Ok(body) if !context.is_over() => {
                let record = RecordToWrite {
                    event_record_id: entry.id,
                    filetime: entry.filetime,
                    body: &body,
                };
                match ChunkWriter::new().pack(&record, &context.templates) {
                    Packed::TooLarge => why.too_large += 1,
                    Packed::In(_) | Packed::Full(_) => return Ok(None),
                }
            }
            _ => why.not_rewritten += 1,
        }
    }
    Ok(Some(why))
}

/// The second pass: each generation of each log written as a file.
fn write_logs<R: Read + Seek, S: LogSink>(
    source: &mut R,
    index: &mut Index,
    sink: &mut S,
    limits: Limits,
) -> Result<(), RebuildError> {
    let mut cache = ChunkCache::default();
    let mut names = FileNames::default();
    let entries = std::mem::take(&mut index.entries);
    for log in entries.chunk_by(|a, b| a.log == b.log) {
        let name = (log[0].log != UNKNOWN).then(|| index.logs[log[0].log as usize].clone());
        // Sorted by generation, with the records left out last.
        let generations: Vec<&[Entry]> = log
            .chunk_by(|a, b| a.generation == b.generation)
            .filter(|generation| generation[0].generation != LEFT_OUT)
            .collect();
        // Only the generations with a record that can be written have files, and numbers.
        let mut written = Vec::with_capacity(generations.len());
        for generation in &generations {
            match none_written(source, &mut cache, generation, limits)? {
                None => written.push(true),
                Some(why) => {
                    log::warn!(
                        "rebuild: none of the {} records of a generation of the log {:?} can be \
                         written: it has no file",
                        generation.len(),
                        name.as_ref().map(|name| (&name.computer, &name.channel))
                    );
                    index.report.not_rewritten += why.not_rewritten;
                    index.report.too_large += why.too_large;
                    index.report.generations_not_written += 1;
                    written.push(false);
                }
            }
        }
        let count = written.iter().filter(|&&written| written).count();
        if count == 0 {
            continue;
        }
        let base = names.base(name.as_ref());
        let generations = generations
            .into_iter()
            .zip(written)
            .filter_map(|(generation, written)| written.then_some(generation));
        for (number, generation) in generations.enumerate() {
            let mut file = LogFile {
                name: name.clone(),
                base: base.clone(),
                generation: number + 1,
                generations: count,
                part: 1,
            };
            let mut rest = generation;
            let mut previous = None;
            while !rest.is_empty() {
                let (taken, last) = write_log(
                    source,
                    &mut cache,
                    &mut index.report,
                    &mut names,
                    &file,
                    rest,
                    previous,
                    sink,
                    limits,
                )?;
                rest = &rest[taken..];
                previous = last;
                file.part += 1;
            }
        }
    }
    Ok(())
}

/// Which file is being written.
struct LogFile {
    name: Option<LogName>,
    /// The start of the names of its log's files (see [`FileNames::base`]).
    base: String,
    generation: usize,
    generations: usize,
    part: usize,
}

/// A file being written into a sink. It is created with its first chunk: a log whose records
/// all are too large has no file.
struct OutFile<'s, S: LogSink> {
    sink: &'s mut S,
    name: &'s str,
    file: Option<S::File>,
    chunks: u64,
    records: u64,
}

impl<S: LogSink> OutFile<'_, S> {
    /// Writes the chunk that `chunk` holds, with its records numbered on from the last one's.
    fn write(&mut self, chunk: ChunkWriter) -> io::Result<()> {
        let first_number = self.records + 1;
        self.records += chunk.records();
        let chunk = chunk.finish_numbered(first_number);
        let file = match &mut self.file {
            Some(file) => file,
            None => {
                let mut file = self.sink.create(self.name)?;
                // The file header, once the chunks are known.
                file.write_all(&[0; crate::evtx_parser::EVTX_FILE_HEADER_SIZE])?;
                self.file.insert(file)
            }
        };
        file.write_all(&chunk)?;
        self.chunks += 1;
        Ok(())
    }

    /// Writes the file header and hands the file to the sink. Gives whether there is a file.
    fn finish(mut self, next_record_id: u64) -> io::Result<bool> {
        let Some(mut file) = self.file.take() else {
            return Ok(false);
        };
        let header = file_header(self.chunks as usize, next_record_id, false);
        let written = file
            .seek(SeekFrom::Start(0))
            .and_then(|_| file.write_all(&header));
        match written {
            Ok(()) => self.sink.finish(self.name, file)?,
            Err(err) => {
                abort(&mut *self.sink, self.name, file);
                return Err(err);
            }
        }
        Ok(true)
    }
}

impl<S: LogSink> Drop for OutFile<'_, S> {
    /// A file that is not finished is not a log.
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            abort(&mut *self.sink, self.name, file);
        }
    }
}

/// Hands `file`, which could not be written whole, back to `sink`.
fn abort<S: LogSink>(sink: &mut S, name: &str, file: S::File) {
    if let Err(err) = sink.abort(name, file) {
        log::warn!("rebuild: {name}, which could not be written whole, is still there: {err}");
    }
}

/// Writes `entries` (of one generation, in the order of their IDs) into one file, as many as
/// fit in it, after the part whose last record was `previous`. Gives how many it took, and the
/// last record written so far.
#[allow(clippy::too_many_arguments)]
fn write_log<R: Read + Seek, S: LogSink>(
    source: &mut R,
    cache: &mut ChunkCache,
    report: &mut RebuildReport,
    names: &mut FileNames,
    log: &LogFile,
    entries: &[Entry],
    previous: Option<RecordPoint>,
    sink: &mut S,
    limits: Limits,
) -> Result<(usize, Option<RecordPoint>), RebuildError> {
    let file_name = names.file(log);
    let write_err = |source| RebuildError::Write {
        file: file_name.clone(),
        source,
    };
    let mut out = OutFile {
        sink,
        name: &file_name,
        file: None,
        chunks: 0,
        records: 0,
    };
    let mut writer = ChunkWriter::new();
    let mut context = ChunkContext::new(limits.context);
    let mut first: Option<RecordPoint> = None;
    let mut last = previous;
    let mut missing = Vec::new();
    let mut sources = SourceCounts::default();
    let mut too_large = 0;
    let mut taken = entries.len();
    'records: for (at, entry) in entries.iter().enumerate() {
        // Again when the chunk is full, or its templates take too much: into the next chunk.
        loop {
            let fresh = context.size() == 0;
            let chunk = cache.get(source, entry.chunk)?;
            let read = read_record_body(chunk, entry, &mut context);
            if context.is_over() {
                // What this record and the ones before it read takes too much: the chunk is
                // done, and the record is read again into the next.
                if fresh {
                    log::warn!(
                        "rebuild: record {} in chunk {} takes too much to write",
                        entry.id,
                        entry.chunk
                    );
                    report.not_rewritten += 1;
                    context = ChunkContext::new(limits.context);
                    break;
                }
                context = ChunkContext::new(limits.context);
                if writer.is_empty() {
                    continue;
                }
                out.write(std::mem::replace(&mut writer, ChunkWriter::new()))
                    .map_err(write_err)?;
                if out.chunks == limits.chunks {
                    taken = at;
                    break 'records;
                }
                continue;
            }
            let body = match read {
                Ok(body) => body,
                Err(err) => {
                    log::warn!(
                        "rebuild: record {} in chunk {} can't be written again: {err}",
                        entry.id,
                        entry.chunk
                    );
                    report.not_rewritten += 1;
                    break;
                }
            };
            let record = RecordToWrite {
                event_record_id: entry.id,
                filetime: entry.filetime,
                body: &body,
            };
            match writer.pack(&record, &context.templates) {
                Packed::In(_) => {}
                Packed::TooLarge => {
                    log::warn!(
                        "rebuild: record {} in chunk {} does not fit in a chunk with its \
                         templates",
                        entry.id,
                        entry.chunk
                    );
                    too_large += 1;
                    context = ChunkContext::new(limits.context);
                    break;
                }
                Packed::Full(full) => {
                    out.write(full).map_err(write_err)?;
                    context = ChunkContext::new(limits.context);
                    if out.chunks == limits.chunks {
                        // The file is full: the record goes in the next part.
                        taken = at;
                        break 'records;
                    }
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
            break;
        }
    }
    if !writer.is_empty() {
        out.write(writer).map_err(write_err)?;
    }
    report.too_large += too_large;
    let (chunks, records) = (out.chunks, out.records);
    let next_record_id = last.map_or(1, |last| last.event_record_id.saturating_add(1));
    let written = out.finish(next_record_id).map_err(write_err)?;
    let (true, Some(first), Some(last_point)) = (written, first, last) else {
        // Nothing fit: no file. (An empty one is a valid log, but says nothing.)
        names.forget(&file_name);
        return Ok((taken, last));
    };
    report.logs.push(RebuiltLog {
        file_name,
        log: log.name.clone(),
        generation: log.generation,
        generations: log.generations,
        part: log.part,
        records,
        chunks,
        first,
        last: last_point,
        missing,
        sources,
        too_large,
    });
    Ok((taken, last))
}

/// The file names given so far, to give none twice. Compared without case, as Windows and
/// macOS compare them.
///
/// Each log's files are named from one base, its channel and computer, which is given a `~2`
/// (and on) once when another log has it: then `_gen2` or `_part2` after it is of the same log.
/// No base is another's with such an ending, so no file name can pass for another log's.
#[derive(Default)]
struct FileNames {
    /// The bases given, and each of them without the endings that a file's name can add.
    bases: HashSet<String>,
    stems: HashSet<String>,
    used: HashSet<String>,
}

impl FileNames {
    /// The start of the names of the files of the log called `name` (`None` for records whose
    /// log is not known).
    fn base(&mut self, name: Option<&LogName>) -> String {
        let stem = match name {
            Some(name) => format!(
                "{}_{}",
                name_part(&name.channel, MAX_CHANNEL_PART),
                name_part(&name.computer, MAX_COMPUTER_PART)
            ),
            None => UNKNOWN_LOG.to_string(),
        };
        let mut base = stem.clone();
        let mut n = 2;
        loop {
            let lower = base.to_lowercase();
            let stripped = endings_stripped(&lower);
            // Not another's, nor another's with an ending, nor one that another is with one.
            if !self.stems.contains(&lower)
                && !stripped[1..].iter().any(|stem| self.bases.contains(stem))
            {
                self.bases.insert(lower);
                self.stems.extend(stripped);
                return base;
            }
            base = format!("{stem}~{n}");
            n += 1;
        }
    }

    /// The name of `log`'s file.
    fn file(&mut self, log: &LogFile) -> String {
        let mut stem = log.base.clone();
        if log.generations > 1 {
            stem.push_str(&format!("_gen{}", log.generation));
        }
        if log.part > 1 {
            stem.push_str(&format!("_part{}", log.part));
        }
        let mut name = format!("{stem}.evtx");
        // Bases never give two files one name: this is only a second check.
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

/// `name`, then `name` without each ending that [`FileNames::file`] can add: `_part<n>`,
/// `_gen<n>`, or both.
fn endings_stripped(name: &str) -> Vec<String> {
    fn strip<'n>(name: &'n str, ending: &str) -> Option<&'n str> {
        let (start, number) = name.rsplit_once(ending)?;
        (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(start)
    }
    let mut stems = vec![name.to_string()];
    let without_part = strip(name, "_part");
    stems.extend(without_part.map(str::to_string));
    stems.extend(strip(without_part.unwrap_or(name), "_gen").map(str::to_string));
    stems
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
    if is_device_name(&part) {
        part.insert(0, '_');
    }
    part
}

/// Whether Windows takes a file called `name`, with any extension, for a device.
fn is_device_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or_default().trim_end();
    let upper = base.to_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    // `COM1` to `COM9` and `LPT1` to `LPT9`, and with a superscript digit.
    let mut chars = upper.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let rest: Vec<char> = chars.collect();
    matches!(prefix.as_str(), "COM" | "LPT")
        && matches!(rest.as_slice(), [c] if c.is_ascii_digit() || "¹²³".contains(*c))
}

/// Whether `name` is one file name that stays in the directory it is joined to on any system.
pub(crate) fn is_safe_file_name(name: &str) -> bool {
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
    fn a_gap_between_two_parts_of_a_file_is_reported() {
        // The log written in parts of 2 chunks, without the records `gone`.
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/security.evtx");
        let log = std::fs::read(path).unwrap();
        let parts = |gone: std::ops::Range<u64>| {
            let mut source = Cursor::new(log.clone());
            let mut index = Index::default();
            let settings = ParserSettings::new();
            index_records(&mut source, &settings, &|_| RecordSource::Chunk, &mut index).unwrap();
            index.entries.retain(|entry| !gone.contains(&entry.id));
            assign_generations(&mut index);
            let limits = Limits {
                chunks: 2,
                ..LIMITS
            };
            write_logs(&mut source, &mut index, &mut MemorySink::default(), limits).unwrap();
            let mut parts: Vec<RebuiltLog> = index
                .report
                .logs
                .into_iter()
                .filter(|log| log.file_name.starts_with("Security_WIN-03DLIIOFRRA"))
                .collect();
            parts.sort_by_key(|part| part.part);
            parts
        };
        let whole = parts(0..0);
        assert!(whole.len() > 2);
        let end = whole[0].last.event_record_id;
        // The records after the first part's last are gone: the second part says so.
        let parts = parts(end + 1..end + 51);
        assert_eq!(parts[0].last, whole[0].last);
        assert_eq!(
            parts[1].missing[0],
            MissingRange {
                first_id: end + 1,
                last_id: end + 50,
                previous: parts[0].last,
                next: parts[1].first,
            }
        );
        let missing: u64 = parts.iter().map(RebuiltLog::missing_records).sum();
        assert_eq!(missing, 50);
    }

    #[test]
    fn a_chunk_context_counts_the_bytes_that_its_templates_hold() {
        let mut context = ChunkContext::new(50_000);
        assert_eq!(context.size(), 0);
        context.add(Template {
            guid: [0; 16],
            body: vec![Tok::Raw(vec![0; 100_000])],
        });
        assert!(context.size() > 100_000);
        assert!(context.is_over());
    }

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
            ("COM¹", "_COM¹"),
            ("lpt².x", "_lpt².x"),
            ("COM10", "COM10"),
            ("COMA", "COMA"),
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

    /// The names of the files of the log of `computer` (in `Security`), of `generations`
    /// generations and `parts` parts each.
    fn names_of(
        names: &mut FileNames,
        computer: &str,
        generations: usize,
        parts: usize,
    ) -> Vec<String> {
        let name = LogName {
            computer: computer.to_string(),
            channel: "Security".to_string(),
        };
        let base = names.base(Some(&name));
        let mut files = Vec::new();
        for generation in 1..=generations {
            for part in 1..=parts {
                files.push(names.file(&LogFile {
                    name: Some(name.clone()),
                    base: base.clone(),
                    generation,
                    generations,
                    part,
                }));
            }
        }
        files
    }

    #[test]
    fn file_names_differ_without_case() {
        let mut names = FileNames::default();
        assert_eq!(names_of(&mut names, "PC", 1, 1), ["Security_PC.evtx"]);
        assert_eq!(names_of(&mut names, "pc", 1, 1), ["Security_pc~2.evtx"]);
        assert_eq!(names_of(&mut names, "P/C", 1, 1), ["Security_P%4C.evtx"]);
    }

    #[test]
    fn the_files_of_a_log_share_the_start_of_their_names() {
        // A log whose base another log has keeps one `~2` in every file, before `_gen` and
        // `_part`.
        let mut names = FileNames::default();
        assert_eq!(
            names_of(&mut names, "PC", 2, 2),
            [
                "Security_PC_gen1.evtx",
                "Security_PC_gen1_part2.evtx",
                "Security_PC_gen2.evtx",
                "Security_PC_gen2_part2.evtx"
            ]
        );
        assert_eq!(
            names_of(&mut names, "pc", 2, 2),
            [
                "Security_pc~2_gen1.evtx",
                "Security_pc~2_gen1_part2.evtx",
                "Security_pc~2_gen2.evtx",
                "Security_pc~2_gen2_part2.evtx"
            ]
        );
    }

    #[test]
    fn no_file_name_passes_for_another_logs() {
        // Computers named as another's file would be: their logs get bases of their own,
        // whichever comes first.
        let mut names = FileNames::default();
        assert_eq!(
            names_of(&mut names, "PC", 2, 2)[1],
            "Security_PC_gen1_part2.evtx"
        );
        assert_eq!(
            names_of(&mut names, "PC_gen1", 1, 2),
            ["Security_PC_gen1~2.evtx", "Security_PC_gen1~2_part2.evtx"]
        );
        assert_eq!(
            names_of(&mut names, "PC_part2", 1, 1),
            ["Security_PC_part2~2.evtx"]
        );
        assert_eq!(
            names_of(&mut names, "PC_gen2_part2", 1, 1),
            ["Security_PC_gen2_part2~2.evtx"]
        );

        let mut names = FileNames::default();
        assert_eq!(
            names_of(&mut names, "PC_gen1", 1, 1),
            ["Security_PC_gen1.evtx"]
        );
        assert_eq!(
            names_of(&mut names, "PC_part2", 1, 1),
            ["Security_PC_part2.evtx"]
        );
        assert_eq!(
            names_of(&mut names, "PC", 2, 2),
            [
                "Security_PC~2_gen1.evtx",
                "Security_PC~2_gen1_part2.evtx",
                "Security_PC~2_gen2.evtx",
                "Security_PC~2_gen2_part2.evtx",
            ]
        );
        // Only endings that a file's name can have count.
        assert_eq!(
            names_of(&mut names, "PC_genX", 1, 1),
            ["Security_PC_genX.evtx"]
        );
    }
}
