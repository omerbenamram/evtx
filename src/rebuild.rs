//! Rebuilding event logs: the records of EVTX files and of carves, written back as clean EVTX
//! files, a set of files for each log, with a report of what was written and what was lost.
//!
//! [`Rebuild`] takes one or more inputs: EVTX files, which can be damaged
//! ([`Rebuild::evtx`]), and carves ([`Rebuild::carve`]). It reads each record that the parser
//! gives from them, sorts the records into the logs that they name, drops copies, and writes
//! each log as EVTX files that Event Viewer and other EVTX tools open: into a directory
//! ([`Rebuild::write_to`]) or into memory ([`Rebuild::into_memory`]).
//!
//! # Logs, generations and files
//!
//! - A *log* is a channel on a computer: the `Channel` and `Computer` elements of a record's
//!   `System` element, as the parser renders them. A record that does not name both as plain
//!   text goes to the unknown log. So does the record of a log first seen after 4,096 others
//!   ([`RebuildReport::past_log_limit`] counts those).
//! - A log that was cleared, or archived and started again, uses its record IDs again. The
//!   rebuild infers such *generations* from the records: within a log, records are taken in
//!   the order of their IDs, and a record goes on the generation that it continues (whose last
//!   ID is the one before its own), else on the one whose last timestamp is nearest to its own.
//!   Records with the same ID go on different generations, and one that no generation takes
//!   starts a new one. Generations whose IDs do not overlap are not told apart: they are one
//!   generation, with the IDs between them missing.
//! - Each generation is a file. The first, by the timestamp of its first record, is named
//!   `<channel>_<computer>.evtx` (`/` in the channel is `%4`, as Windows names its logs), later
//!   ones `_gen2`, `_gen3` and on, and the unknown log `unknown-log.evtx`. A generation that
//!   needs more than 65,535 chunks goes on in parts: `_part2` and on. When two logs would get
//!   the same name (compared without case), the second gets `~2` after its channel and computer
//!   in all of its file names.
//! - Two records of a log with the same ID and timestamp that render the same are one record
//!   found twice, in one input or in several. One copy is written: from a chunk if any copy is
//!   in one, then from a compressed chunk, then from a chunk's slack, then a lone record; of
//!   copies from the same kind of place, from the first input and chunk.
//!   [`RebuildReport::duplicates`] counts the copies dropped.
//!
//! # What a file holds
//!
//! A file holds the records of its generation in the order of their IDs, renumbered from 1, in
//! as few chunks as they fit in. Each record renders as the parser renders it in its input.
//! The chunks and the file header are clean, and their CRC32s match. The BinXML of each record
//! is written again, with the names and template definitions that it uses, so its bytes can
//! differ from the input's. Each file header names format version 3.1, and a file has as many
//! chunks as it needs, not the size that the log was set to.
//!
//! # What is lost
//!
//! Every record that the parser gives from an input is either in a file or counted once in
//! the [`RebuildReport`]: it could not be read or rendered, it can't be written so that it
//! renders the same, it does not fit in a chunk with its templates, or it is past the limit
//! of files. For a carve, the report also counts the source bytes that could not be read and
//! the lone records that the carve left out (see [`CarveLosses`]).
//! [`RebuildReport::is_incomplete`] says whether anything was lost.
//!
//! The record IDs missing from a file are listed in [`RebuiltFile::missing`]. Each range of
//! missing IDs comes with the records on either side of it. Their timestamps are what the
//! surviving records say, not bounds on when the missing events were written: a clock can be
//! set back.
//!
//! # When a rebuild fails
//!
//! Each file is written under a temporary name in its directory and gets its name only once
//! it is whole. A rebuild that fails removes the file that it was writing, and its
//! [`RebuildFailure`] lists the files that it completed. A process that is killed leaves the
//! file that it was writing under its temporary name, which ends in `.partial`.
//!
//! # Example
//!
//! ```no_run
//! use evtx::carve::CarvedEvtx;
//! use evtx::rebuild::{OutputDir, Rebuild};
//! use std::fs::File;
//!
//! let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
//! let dir = OutputDir::new("rebuilt");
//! let report = Rebuild::from_carve(&mut carved).write_to(&dir)?;
//! for file in &report.files {
//!     eprintln!("{}: {} records", file.file_name, file.records);
//!     for gap in &file.missing {
//!         eprintln!("  missing {:?}", gap.ids());
//!     }
//! }
//! // Written as the logs are: never over an existing file unless the directory says so.
//! dir.write_report(&report)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

use serde::ser::{SerializeMap, SerializeStruct};
use serde::{Serialize, Serializer};

use crate::binxml::compiled::ChunkBudget;
use crate::binxml::ir::{RecordContent, ValidatedValue};
use crate::binxml::value_variant::BinXmlValue;
use crate::carve::portable::{
    ChunkWriter, Fail, Names, Packed, RecordToWrite, Request, Space, Template, TemplateIndex,
    Templates, Tok, heap_size, read_chunk_template, read_stream,
};
use crate::carve::{CarvedEvtx, ChunkOrigin, LoneRecordLosses, file_header};
use crate::err::{ChunkError, EvtxError};
use crate::evtx_parser::read_chunk_bytes;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EvtxRecord};
use crate::model::ir::{Element, IrTree, Node};
use crate::mta::{Source, source, text};
use crate::utils::bytes;
use crate::utils::windows::filetime_to_timestamp;
use crate::{AnsiCodec, EvtxChunk, EvtxParser, ParserSettings, Timestamp};

/// The name of the files of the records whose log is not known.
const UNKNOWN_LOG: &str = "unknown-log";
/// How many logs are told apart; the records of further logs go to the unknown log.
const MAX_LOGS: usize = 4096;
/// How many generations one log may have.
const MAX_GENERATIONS: usize = 128;
/// How many generations all logs may have, which is how many files are written but for parts.
const MAX_FILES: usize = 16384;
/// The most chunks that a file header can count.
const MAX_CHUNKS: u64 = u16::MAX as u64;
/// How many inputs a rebuild takes: each record's input is kept in 16 bits.
const MAX_INPUTS: usize = 1 << 16;
/// How many chunks of the inputs are kept when the logs are written: 32 MiB.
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

/// The name of the report that [`OutputDir::write_report`] writes.
pub const REPORT_FILE_NAME: &str = "rebuild-report.json";

/// Where a record that went into a rebuilt file was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RecordSource {
    /// In a chunk, as the input holds it: an EVTX file's chunk, or a chunk that a carve found
    /// as it is.
    Chunk,
    /// In a chunk that a carve decoded from NTFS-compressed data.
    CompressedChunk,
    /// In the slack of a chunk, past its records ([`RebuildOptions::recover_records`]).
    Slack,
    /// Outside every chunk that a carve found
    /// (see [`CarvedEvtx::lone_records`](crate::carve::CarvedEvtx::lone_records)).
    LoneRecord,
}

impl RecordSource {
    const ALL: [RecordSource; 4] = [
        RecordSource::Chunk,
        RecordSource::CompressedChunk,
        RecordSource::Slack,
        RecordSource::LoneRecord,
    ];

    /// Of copies of one record, the one with the lowest is written: the most certain place.
    fn priority(self) -> u8 {
        match self {
            RecordSource::Chunk => 0,
            RecordSource::CompressedChunk => 1,
            RecordSource::Slack => 2,
            RecordSource::LoneRecord => 3,
        }
    }

    /// Its name in the report.
    fn name(self) -> &'static str {
        match self {
            RecordSource::Chunk => "chunk",
            RecordSource::CompressedChunk => "compressed_chunk",
            RecordSource::Slack => "slack",
            RecordSource::LoneRecord => "lone_record",
        }
    }
}

impl fmt::Display for RecordSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            RecordSource::Chunk => "in chunks",
            RecordSource::CompressedChunk => "in compressed chunks",
            RecordSource::Slack => "in chunk slack",
            RecordSource::LoneRecord => "lone",
        })
    }
}

/// How many records of a file were found in each kind of place. It serializes as a map from
/// each [`RecordSource`], in `snake_case`, to its count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceCounts([u64; RecordSource::ALL.len()]);

impl SourceCounts {
    fn add(&mut self, source: RecordSource) {
        self.0[usize::from(source.priority())] += 1;
    }

    /// How many records were found in `source`.
    pub fn get(&self, source: RecordSource) -> u64 {
        self.0[usize::from(source.priority())]
    }

    /// Each kind of place, with how many records were found there.
    pub fn iter(&self) -> impl Iterator<Item = (RecordSource, u64)> + '_ {
        RecordSource::ALL
            .into_iter()
            .map(|source| (source, self.get(source)))
    }
}

impl Serialize for SourceCounts {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(RecordSource::ALL.len()))?;
        for (source, count) in self.iter() {
            map.serialize_entry(source.name(), &count)?;
        }
        map.end()
    }
}

/// A record's event record ID and timestamp, from its record header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RecordPoint {
    /// The record's event record ID.
    pub event_record_id: u64,
    /// The record's timestamp. It serializes in RFC 3339.
    pub timestamp: Timestamp,
}

/// A range of record IDs that a rebuilt file does not have, between two records that it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingRange {
    previous: RecordPoint,
    next: RecordPoint,
}

impl MissingRange {
    /// The IDs missing.
    pub fn ids(&self) -> RangeInclusive<u64> {
        self.previous.event_record_id + 1..=self.next.event_record_id - 1
    }

    /// How many IDs are missing.
    pub fn count(&self) -> u64 {
        self.next.event_record_id - self.previous.event_record_id - 1
    }

    /// The record with the ID before the range. In a file's part after the first, the range
    /// before its first record follows the last record of the part before.
    pub fn previous(&self) -> RecordPoint {
        self.previous
    }

    /// The record with the ID after the range.
    pub fn next(&self) -> RecordPoint {
        self.next
    }
}

impl Serialize for MissingRange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let ids = self.ids();
        let mut range = serializer.serialize_struct("MissingRange", 5)?;
        range.serialize_field("first_id", ids.start())?;
        range.serialize_field("last_id", ids.end())?;
        range.serialize_field("count", &self.count())?;
        range.serialize_field("previous", &self.previous)?;
        range.serialize_field("next", &self.next)?;
        range.end()
    }
}

/// The log that records name in their `System` element.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[non_exhaustive]
pub struct LogName {
    /// The text of the `Computer` element.
    pub computer: String,
    /// The text of the `Channel` element.
    pub channel: String,
}

/// How many records of a file came from one input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct InputRecords {
    /// The input, by its position among the inputs given, from 0.
    pub input: usize,
    /// How many records came from it.
    pub records: u64,
}

/// One file that a rebuild wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RebuiltFile {
    /// The file's name, which is safe on any file system.
    pub file_name: String,
    /// The log of its records, or `None` for the unknown log.
    pub log: Option<LogName>,
    /// Which of its log's generations it holds, by the order of their first records'
    /// timestamps, counting only those that have files.
    pub generation: NonZeroU32,
    /// How many generations of its log have files. While a rebuild runs, and in the files of
    /// a [`RebuildFailure`], it counts those written so far.
    pub generations: NonZeroU32,
    /// Which part of its generation it is: a generation of more than 65,535 chunks goes on in
    /// another file.
    pub part: NonZeroU32,
    /// How many records it holds.
    pub records: u64,
    /// How many chunks it holds them in.
    pub chunks: u64,
    /// Its first record, by ID.
    pub first: RecordPoint,
    /// Its last record, by ID.
    pub last: RecordPoint,
    /// The ranges of record IDs missing between its first record and its last, and, in a part
    /// after the first, between the last record of the part before and its first. For the
    /// unknown log, whose records can come from many logs, they say little.
    pub missing: Vec<MissingRange>,
    /// Where its records were found.
    pub sources: SourceCounts,
    /// How many of its records came from each input, for the inputs that it has records of, in
    /// the order of the inputs.
    pub inputs: Vec<InputRecords>,
    /// How many records of its generation were left out of it because they do not fit in a
    /// chunk with their templates and names. Their IDs are among the missing ones.
    pub too_large: u64,
}

impl RebuiltFile {
    /// How many record IDs are missing in all.
    pub fn missing_records(&self) -> u64 {
        self.missing.iter().map(MissingRange::count).sum()
    }
}

/// What a carve lost before its records reached the rebuild.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CarveLosses {
    /// Source bytes that could not be read
    /// ([`CarvedEvtx::unreadable_bytes`](crate::carve::CarvedEvtx::unreadable_bytes)).
    pub unreadable_bytes: u64,
    /// Lone records that the carve found but that its virtual file does not give, as
    /// [`CarvedEvtx::lone_record_losses`](crate::carve::CarvedEvtx::lone_record_losses) said
    /// once the rebuild had read the whole virtual file.
    pub lone_records: LoneRecordLosses,
}

/// What a rebuild read from one input, and lost there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct InputReport {
    /// The records that the parser found in the input's readable chunks: those written, their
    /// copies, those that could not be written, and those that it could not render. Records
    /// that it could not read at all are not counted here, as their number is not known: see
    /// `unreadable_records`.
    pub records: u64,
    /// Chunks that the parser could not read: their records are lost.
    pub unreadable_chunks: u64,
    /// Records that the parser could not read or render. A carve's lone records that it
    /// left out of its chunks are not counted here, but in `carve`.
    pub unreadable_records: u64,
    /// What the carve lost, for an input given with [`Rebuild::carve`]; `None` for an EVTX
    /// file.
    pub carve: Option<CarveLosses>,
}

/// What a rebuild wrote, and what it lost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuildReport {
    /// The files written, by name.
    pub files: Vec<RebuiltFile>,
    /// Each input, in the order given.
    pub inputs: Vec<InputReport>,
    /// Copies of a record that were dropped.
    pub duplicates: u64,
    /// Records that can't be written so that they render the same: a name, a template
    /// definition or a BinXML value that they use can't be read to be written again, or the
    /// input changed between the rebuild's two reads of it.
    pub not_rewritten: u64,
    /// Records too large for a chunk with their templates and names.
    pub too_large: u64,
    /// Records left out because their log had 128 generations already, or all logs had
    /// 16,384 between them.
    pub over_file_limit: u64,
    /// Records that name a log but went to the unknown log, because they name it after 4,096
    /// other logs. They are not lost.
    pub past_log_limit: u64,
    /// Generations of a log none of whose records could be written: they have no file, and
    /// no number among the log's generations. Their records are counted in
    /// [`not_rewritten`](Self::not_rewritten) or [`too_large`](Self::too_large).
    pub generations_not_written: u64,
}

impl RebuildReport {
    /// How many records the inputs held but no file holds, counting each record once: those
    /// that the parser could not read or render, those that could not be written, and a
    /// carve's lone records that it left out.
    pub fn records_left_out(&self) -> u64 {
        let inputs: u64 = self
            .inputs
            .iter()
            .map(|input| {
                input.unreadable_records + input.carve.map_or(0, |carve| carve.lone_records.total())
            })
            .sum();
        inputs + self.not_rewritten + self.too_large + self.over_file_limit
    }

    /// Whether something that the inputs held is in no file: a record
    /// ([`records_left_out`](Self::records_left_out)), a chunk that could not be read, or
    /// source bytes of a carve that could not be read.
    pub fn is_incomplete(&self) -> bool {
        self.records_left_out() > 0
            || self.inputs.iter().any(|input| {
                input.unreadable_chunks > 0
                    || input.carve.is_some_and(|carve| carve.unreadable_bytes > 0)
            })
    }
}

impl Serialize for RebuildReport {
    /// The report's fields, then `records_left_out` and `incomplete`.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut report = serializer.serialize_struct("RebuildReport", 10)?;
        report.serialize_field("files", &self.files)?;
        report.serialize_field("inputs", &self.inputs)?;
        report.serialize_field("duplicates", &self.duplicates)?;
        report.serialize_field("not_rewritten", &self.not_rewritten)?;
        report.serialize_field("too_large", &self.too_large)?;
        report.serialize_field("over_file_limit", &self.over_file_limit)?;
        report.serialize_field("past_log_limit", &self.past_log_limit)?;
        report.serialize_field("generations_not_written", &self.generations_not_written)?;
        report.serialize_field("records_left_out", &self.records_left_out())?;
        report.serialize_field("incomplete", &self.is_incomplete())?;
        report.end()
    }
}

/// Why a rebuild stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RebuildError {
    /// An input could not be read as EVTX data at all.
    #[error("failed to read input {input} as EVTX data")]
    Parse {
        /// The input, by its position among the inputs given.
        input: usize,
        #[source]
        source: EvtxError,
    },
    /// A chunk that the first read of an input gave could not be read again to be written.
    #[error("failed to read chunk {chunk} of input {input} again")]
    Read {
        /// The input, by its position among the inputs given.
        input: usize,
        /// The chunk's number in the input.
        chunk: u64,
        #[source]
        source: ChunkError,
    },
    /// A file could not be created or written.
    #[error("failed to write the rebuilt file `{file}`")]
    Write {
        /// The file's name.
        file: String,
        #[source]
        source: io::Error,
    },
    /// The rebuild was given more inputs than it takes: 65,536.
    #[error("a rebuild takes at most {MAX_INPUTS} inputs")]
    TooManyInputs,
}

/// A rebuild that stopped, and the files that it had completed: each of them is whole.
#[derive(Debug, thiserror::Error)]
#[error("the rebuild stopped after it wrote {} files", completed.len())]
#[non_exhaustive]
pub struct RebuildFailure {
    /// Why it stopped.
    #[source]
    pub cause: RebuildError,
    /// The files that it wrote whole before it stopped.
    pub completed: Vec<RebuiltFile>,
}

/// What a rebuild does with a file that is in its directory under the name of a file that it
/// writes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ExistingFiles {
    /// The rebuild fails, and the file stays as it was.
    #[default]
    Refuse,
    /// The file is replaced, unless it is one that [`OutputDir::protect`] names.
    Replace,
}

/// A directory to write rebuilt files into, and what may happen to the files there.
///
/// Each file is written under a temporary name in the directory, `<name>.<random>.partial`,
/// and gets its name once it is whole. With [`ExistingFiles::Refuse`], it gets the name only
/// if no file has it, checked and named in one step (a hard link) where the file system has
/// hard links, so that a file that appears meanwhile is not replaced. On a file system without
/// hard links (FAT, exFAT, some network shares), the file is copied to a new file of that
/// name, created only if no file has it; a process killed during the copy leaves that file
/// part-written. With [`ExistingFiles::Replace`], the file is renamed over any file of that
/// name, which replaces it in one step on Unix and Windows.
#[derive(Debug, Clone)]
pub struct OutputDir {
    path: PathBuf,
    existing: ExistingFiles,
    protected: Vec<PathBuf>,
}

impl OutputDir {
    /// The directory at `path`, created when the first file is written if it is not there.
    /// It refuses to replace files ([`ExistingFiles::Refuse`]).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        OutputDir {
            path: path.into(),
            existing: ExistingFiles::Refuse,
            protected: Vec::new(),
        }
    }

    /// What to do with a file that has the name of a file written.
    pub fn existing_files(mut self, existing: ExistingFiles) -> Self {
        self.existing = existing;
        self
    }

    /// Never replace the file at `path`, under any of its names (a hard link, another
    /// spelling), such as an input of the rebuild.
    pub fn protect(mut self, path: impl Into<PathBuf>) -> Self {
        self.protected.push(path.into());
        self
    }

    /// The directory.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `report` as JSON into the directory, as [`REPORT_FILE_NAME`], the way the
    /// rebuilt files are written. Gives its path.
    pub fn write_report(&self, report: &RebuildReport) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.path)?;
        let mut file = StagedFile::create(self, REPORT_FILE_NAME)?;
        serde_json::to_writer_pretty(&mut file, report)?;
        file.write_all(b"\n")?;
        let path = file.target.clone();
        file.commit()?;
        Ok(path)
    }
}

/// Which records a rebuild takes, and how it reads them.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RebuildOptions {
    recover_records: bool,
    validate_checksums: bool,
    threads: usize,
    ansi_codec: AnsiCodec,
}

impl Default for RebuildOptions {
    fn default() -> Self {
        RebuildOptions {
            recover_records: false,
            validate_checksums: false,
            threads: 0,
            ansi_codec: encoding_rs::WINDOWS_1252,
        }
    }
}

impl RebuildOptions {
    /// The defaults: no records from chunk slack, chunks whose CRC32s do not match are read,
    /// as many threads as CPUs, and ANSI strings in windows-1252.
    pub fn new() -> Self {
        Self::default()
    }

    /// Also take the records in the slack of each chunk, past its records, as the parser does
    /// with `ParserSettings::recover_records`.
    pub fn recover_records(mut self, recover_records: bool) -> Self {
        self.recover_records = recover_records;
        self
    }

    /// Take no records from a chunk whose CRC32s do not match, as the parser does with
    /// `ParserSettings::validate_checksums`.
    pub fn validate_checksums(mut self, validate_checksums: bool) -> Self {
        self.validate_checksums = validate_checksums;
        self
    }

    /// How many threads read the inputs the first time: 0 (the default) for as many as there
    /// are CPUs. Without the `multithreading` feature, one.
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// The code page of ANSI strings, which can name a record's log and which a record is
    /// compared with its copies in.
    pub fn ansi_codec(mut self, ansi_codec: AnsiCodec) -> Self {
        self.ansi_codec = ansi_codec;
        self
    }

    /// How the parser reads the inputs: these options, and the default rendering, so that
    /// what a record is compared and named by does not depend on any presentation setting.
    fn parser_settings(&self) -> ParserSettings {
        ParserSettings::new()
            .num_threads(self.threads)
            .recover_records(self.recover_records)
            .validate_checksums(self.validate_checksums)
            .ansi_codec(self.ansi_codec)
    }
}

/// A rebuild of the logs in one or more inputs (see the [module docs](self)).
///
/// ```no_run
/// use evtx::carve::CarvedEvtx;
/// use evtx::rebuild::{Rebuild, RebuildOptions};
/// use std::fs::File;
///
/// // A damaged log and a carve of a disk image, with copies of each other's records.
/// let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
/// let rebuilt = Rebuild::from_evtx(File::open("Security.evtx")?)
///     .carve(&mut carved)
///     .options(RebuildOptions::new().recover_records(true))
///     .into_memory()?;
/// for file in &rebuilt.files {
///     eprintln!("{}: {} bytes", file.file.file_name, file.bytes.len());
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Rebuild<'a> {
    inputs: Vec<Box<dyn Input + 'a>>,
    options: RebuildOptions,
}

impl fmt::Debug for Rebuild<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rebuild")
            .field("inputs", &self.inputs.len())
            .field("options", &self.options)
            .finish()
    }
}

impl Default for Rebuild<'_> {
    fn default() -> Self {
        Rebuild {
            inputs: Vec::new(),
            options: RebuildOptions::default(),
        }
    }
}

impl<'a> Rebuild<'a> {
    /// A rebuild of no inputs yet, with the default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// A rebuild of one EVTX file (see [`evtx`](Self::evtx)).
    pub fn from_evtx<R: Read + Seek + 'a>(reader: R) -> Self {
        Self::new().evtx(reader)
    }

    /// A rebuild of one carve (see [`carve`](Self::carve)).
    pub fn from_carve<R: Read + Seek + 'a>(carved: &'a mut CarvedEvtx<R>) -> Self {
        Self::new().carve(carved)
    }

    /// Adds an EVTX file, or anything that reads as one, such as a damaged log. Its records
    /// count as found in chunks, or in slack. For a carve, use [`carve`](Self::carve), which
    /// keeps where its records were found and what it lost.
    pub fn evtx<R: Read + Seek + 'a>(mut self, reader: R) -> Self {
        self.inputs.push(Box::new(EvtxInput(reader)));
        self
    }

    /// Adds a carve. Its records count as found where the carve found them, and the report
    /// includes what the carve lost (see [`CarveLosses`]).
    pub fn carve<R: Read + Seek + 'a>(mut self, carved: &'a mut CarvedEvtx<R>) -> Self {
        self.inputs.push(Box::new(carved));
        self
    }

    /// Sets the options.
    pub fn options(mut self, options: RebuildOptions) -> Self {
        self.options = options;
        self
    }

    /// Writes the files into `dir`, which is created if it is not there, as `dir` says.
    pub fn write_to(self, dir: &OutputDir) -> Result<RebuildReport, RebuildFailure> {
        if let Err(source) = std::fs::create_dir_all(&dir.path) {
            return Err(RebuildFailure {
                cause: RebuildError::Write {
                    file: dir.path.display().to_string(),
                    source,
                },
                completed: Vec::new(),
            });
        }
        run(self.inputs, &self.options, &mut DirSink { dir }, LIMITS)
    }

    /// Writes the files into memory.
    pub fn into_memory(self) -> Result<MemoryRebuild, RebuildFailure> {
        let mut sink = MemorySink::default();
        let report = run(self.inputs, &self.options, &mut sink, LIMITS)?;
        let mut bytes: HashMap<String, Vec<u8>> = sink.files.into_iter().collect();
        let files = report
            .files
            .iter()
            .map(|file| MemoryFile {
                bytes: bytes.remove(&file.file_name).unwrap_or_default(),
                file: file.clone(),
            })
            .collect();
        Ok(MemoryRebuild { files, report })
    }
}

/// The files of a rebuild into memory, and its report.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MemoryRebuild {
    /// Each file, in the order of [`RebuildReport::files`].
    pub files: Vec<MemoryFile>,
    /// The report, which lists the same files.
    pub report: RebuildReport,
}

/// A rebuilt file in memory.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MemoryFile {
    /// What the file holds.
    pub file: RebuiltFile,
    /// The file.
    pub bytes: Vec<u8>,
}

/// An input of a rebuild.
trait Input: Read + Seek {
    /// Where the records of each chunk were found, unless they are in its slack.
    fn chunk_sources(&self) -> ChunkSources;
    /// What a carve lost; `None` for an EVTX file.
    fn carve_losses(&self) -> Option<CarveLosses>;
}

/// An EVTX file.
struct EvtxInput<R>(R);

impl<R: Read> Read for EvtxInput<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl<R: Seek> Seek for EvtxInput<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

/// Where the records of each chunk of an input were found.
enum ChunkSources {
    /// In chunks, as the input holds them.
    Chunks,
    /// By chunk number; the chunks past them hold lone records.
    ByChunk(Vec<RecordSource>),
}

impl ChunkSources {
    fn of(&self, chunk: u64) -> RecordSource {
        match self {
            ChunkSources::Chunks => RecordSource::Chunk,
            ChunkSources::ByChunk(sources) => usize::try_from(chunk)
                .ok()
                .and_then(|chunk| sources.get(chunk).copied())
                .unwrap_or(RecordSource::LoneRecord),
        }
    }
}

impl<R: Read + Seek> Input for EvtxInput<R> {
    fn chunk_sources(&self) -> ChunkSources {
        ChunkSources::Chunks
    }

    fn carve_losses(&self) -> Option<CarveLosses> {
        None
    }
}

impl<R: Read + Seek> Input for &mut CarvedEvtx<R> {
    fn chunk_sources(&self) -> ChunkSources {
        let sources = (0..self.chunk_count())
            .map(|n| match self.chunk_origin(n) {
                Some(ChunkOrigin::Lznt1 { .. }) => RecordSource::CompressedChunk,
                Some(ChunkOrigin::LoneRecords) => RecordSource::LoneRecord,
                _ => RecordSource::Chunk,
            })
            .collect();
        ChunkSources::ByChunk(sources)
    }

    fn carve_losses(&self) -> Option<CarveLosses> {
        Some(CarveLosses {
            unreadable_bytes: self.unreadable_bytes(),
            lone_records: self.lone_record_losses(),
        })
    }
}

/// Where rebuilt files go. A file is begun under its name, and is kept only once it is
/// committed: a [`PendingFile`] dropped before that is removed.
trait Sink {
    type Pending<'s>: PendingFile
    where
        Self: 's;

    /// A new, empty file to be named `name`, which is one safe file name.
    fn begin(&mut self, name: &str) -> io::Result<Self::Pending<'_>>;
}

/// A file being written, which gets its name once [`commit`](Self::commit) succeeds.
trait PendingFile: Write + Seek {
    fn commit(self) -> io::Result<()>;
}

/// Writes into an [`OutputDir`].
struct DirSink<'d> {
    dir: &'d OutputDir,
}

impl Sink for DirSink<'_> {
    type Pending<'s>
        = StagedFile
    where
        Self: 's;

    fn begin(&mut self, name: &str) -> io::Result<StagedFile> {
        StagedFile::create(self.dir, name)
    }
}

/// A file written under a temporary name in its directory, and named when it is committed.
/// Dropped before that, it is removed.
struct StagedFile {
    file: Option<File>,
    staging: PathBuf,
    target: PathBuf,
    existing: ExistingFiles,
    protected: Vec<PathBuf>,
}

impl StagedFile {
    /// A file to be named `name` in `dir`.
    fn create(dir: &OutputDir, name: &str) -> io::Result<StagedFile> {
        // The names come from `FileNames`: this is a second check that one can't leave the
        // directory.
        if !is_safe_file_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{name}` is not a safe file name"),
            ));
        }
        let target = dir.path.join(name);
        let mut staged = StagedFile {
            file: None,
            staging: PathBuf::new(),
            target,
            existing: dir.existing,
            protected: dir.protected.clone(),
        };
        // Fail before the work of writing it, where that can be known now.
        staged.check_target()?;
        let random = std::hash::RandomState::new();
        for attempt in 0u64.. {
            let staging = dir
                .path
                .join(format!("{name}.{:016x}.partial", random.hash_one(attempt)));
            match File::options()
                .write(true)
                .read(true)
                .create_new(true)
                .open(&staging)
            {
                Ok(file) => {
                    staged.file = Some(file);
                    staged.staging = staging;
                    return Ok(staged);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists && attempt < 16 => {}
                Err(err) => return Err(err),
            }
        }
        unreachable!("the loop returns")
    }

    /// Fails when the file's name is taken by a file that may not be replaced.
    fn check_target(&self) -> io::Result<()> {
        if let Some(input) = self
            .protected
            .iter()
            .find(|protected| same_file::is_same_file(protected, &self.target).unwrap_or(false))
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is {}, which may not be replaced",
                    self.target.display(),
                    input.display()
                ),
            ));
        }
        if self.existing == ExistingFiles::Refuse && std::fs::symlink_metadata(&self.target).is_ok()
        {
            return Err(self.exists());
        }
        Ok(())
    }

    fn exists(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} is there already", self.target.display()),
        )
    }

    fn file(&mut self) -> &mut File {
        self.file
            .as_mut()
            .expect("a staged file is open until it is committed")
    }

    /// Gives the staged file its name, without replacing a file that has it: as a hard link
    /// where the file system has them, else as a copy into a file created new.
    fn publish_new(&self) -> io::Result<()> {
        match std::fs::hard_link(&self.staging, &self.target) {
            Ok(()) => {
                let _ = std::fs::remove_file(&self.staging);
                Ok(())
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(self.exists()),
            Err(_) => {
                let mut target = match File::options()
                    .write(true)
                    .create_new(true)
                    .open(&self.target)
                {
                    Ok(target) => target,
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(self.exists());
                    }
                    Err(err) => return Err(err),
                };
                let copied = File::open(&self.staging)
                    .and_then(|mut staged| io::copy(&mut staged, &mut target))
                    .and_then(|_| target.sync_all());
                if let Err(err) = copied {
                    drop(target);
                    let _ = std::fs::remove_file(&self.target);
                    return Err(err);
                }
                let _ = std::fs::remove_file(&self.staging);
                Ok(())
            }
        }
    }
}

impl Write for StagedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file().flush()
    }
}

impl Seek for StagedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file().seek(pos)
    }
}

impl PendingFile for StagedFile {
    fn commit(mut self) -> io::Result<()> {
        let mut file = self.file.take().expect("committed once");
        let published = file
            .flush()
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                drop(file);
                self.check_target()
            })
            .and_then(|()| match self.existing {
                ExistingFiles::Refuse => self.publish_new(),
                ExistingFiles::Replace => std::fs::rename(&self.staging, &self.target),
            });
        // On success the staged file has its name, and `drop` finds nothing to remove.
        if published.is_ok() {
            self.staging = PathBuf::new();
        }
        published
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.staging.as_os_str().is_empty()
            && let Err(err) = std::fs::remove_file(&self.staging)
            && err.kind() != io::ErrorKind::NotFound
        {
            log::warn!(
                "rebuild: {}, which could not be written whole, is still there: {err}",
                self.staging.display()
            );
        }
    }
}

/// Keeps the files written in memory.
#[derive(Default)]
struct MemorySink {
    files: Vec<(String, Vec<u8>)>,
}

impl Sink for MemorySink {
    type Pending<'s> = MemoryFileWriter<'s>;

    fn begin(&mut self, name: &str) -> io::Result<MemoryFileWriter<'_>> {
        Ok(MemoryFileWriter {
            sink: self,
            name: name.to_string(),
            data: Cursor::new(Vec::new()),
        })
    }
}

struct MemoryFileWriter<'s> {
    sink: &'s mut MemorySink,
    name: String,
    data: Cursor<Vec<u8>>,
}

impl Write for MemoryFileWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.data.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for MemoryFileWriter<'_> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.data.seek(pos)
    }
}

impl PendingFile for MemoryFileWriter<'_> {
    fn commit(self) -> io::Result<()> {
        self.sink.files.push((self.name, self.data.into_inner()));
        Ok(())
    }
}

/// Rebuilds the logs of `inputs` into `sink`, within `limits`.
fn run<S: Sink>(
    mut inputs: Vec<Box<dyn Input + '_>>,
    options: &RebuildOptions,
    sink: &mut S,
    limits: Limits,
) -> Result<RebuildReport, RebuildFailure> {
    let mut index = Index::default();
    let written = index_inputs(&mut inputs, options, &mut index).and_then(|()| {
        assign_generations(&mut index);
        write_logs(&mut inputs, &mut index, sink, limits)
    });
    let mut report = index.report;
    if let Err(cause) = written {
        return Err(RebuildFailure {
            cause,
            completed: report.files,
        });
    }
    report.files.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(report)
}

/// One record found: which log, where, and what.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Its log, by index in [`Index::logs`].
    log: u32,
    /// Its generation, once known, by number in its log; `None` for a record left out.
    generation: Option<NonZeroU32>,
    id: u64,
    filetime: u64,
    /// What it renders, hashed (see [`RenderHash`]): copies have the same.
    hash: RenderHash,
    /// The input it is in, the chunk of the input, and where its BinXML is in the chunk.
    input: u16,
    chunk: u64,
    binxml_offset: u16,
    binxml_len: u16,
    source: RecordSource,
}

/// What the first read gathers.
#[derive(Default)]
struct Index {
    entries: Vec<Entry>,
    /// Each log, by the index that records name it by; `None` is the unknown log.
    logs: Vec<Option<LogName>>,
    by_name: HashMap<LogName, u32>,
    unknown: Option<u32>,
    report: RebuildReport,
}

impl Index {
    /// The index of the log called `name`, or of the unknown log for `None` and once there
    /// are too many.
    fn log(&mut self, name: Option<LogName>) -> u32 {
        let Some(name) = name else {
            return self.unknown_log();
        };
        if let Some(&log) = self.by_name.get(&name) {
            return log;
        }
        if self.by_name.len() == MAX_LOGS {
            return self.unknown_log();
        }
        let log = self.logs.len() as u32;
        self.by_name.insert(name.clone(), log);
        self.logs.push(Some(name));
        log
    }

    fn unknown_log(&mut self) -> u32 {
        *self.unknown.get_or_insert_with(|| {
            self.logs.push(None);
            (self.logs.len() - 1) as u32
        })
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

/// A record of one chunk that the first read found.
struct Found {
    id: u64,
    filetime: u64,
    hash: RenderHash,
    binxml_offset: u16,
    binxml_len: u16,
    recovered: bool,
    /// Its log, by index in [`ChunkIndex::names`]; `None` when it names none.
    name: Option<u32>,
}

/// What the first read found in one chunk, on the parser's threads.
struct ChunkIndex {
    number: u64,
    records: Vec<Found>,
    /// The logs that its records name, each once.
    names: Vec<LogName>,
    /// Records that the parser could not read.
    read_errors: u64,
    /// Records that the parser could not render.
    render_errors: u64,
    /// Records whose BinXML is not where a chunk can hold it.
    not_rewritten: u64,
}

/// The first read of each input: each record's log, ID, timestamp, hash and place.
fn index_inputs(
    inputs: &mut [Box<dyn Input + '_>],
    options: &RebuildOptions,
    index: &mut Index,
) -> Result<(), RebuildError> {
    if inputs.len() > MAX_INPUTS {
        return Err(RebuildError::TooManyInputs);
    }
    let settings = options.parser_settings();
    // One key for every thread and input, so that copies hash the same; another for each run.
    let key = std::hash::RandomState::new();
    for (number, input) in inputs.iter_mut().enumerate() {
        let report = index_input(&mut **input, number as u16, &settings, &key, index)?;
        index.report.inputs.push(report);
    }
    Ok(())
}

/// The first read of one input, the `number`th.
fn index_input(
    input: &mut (dyn Input + '_),
    number: u16,
    settings: &ParserSettings,
    key: &std::hash::RandomState,
    index: &mut Index,
) -> Result<InputReport, RebuildError> {
    let parse = |source| RebuildError::Parse {
        input: usize::from(number),
        source,
    };
    // The parser reads from where the input is.
    input
        .seek(SeekFrom::Start(0))
        .map_err(|err| parse(err.into()))?;
    let mut report = InputReport::default();
    let sources = input.chunk_sources();
    let mut parser = EvtxParser::from_read_seek(&mut *input)
        .map_err(parse)?
        .with_configuration(settings.clone());
    let key = key.clone();
    for chunk in parser.chunk_pipeline(Err, move |chunk| Ok(index_chunk(chunk, &key))) {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(err) => {
                log::warn!("rebuild: a chunk of input {number} is left out: {err}");
                report.unreadable_chunks += 1;
                continue;
            }
        };
        let chunk_source = sources.of(chunk.number);
        // A chunk of lone records holds zeros for each record that the carve left out of it
        // when it wrote it, which the parser can't read: the carve counts those records.
        if chunk_source != RecordSource::LoneRecord {
            report.unreadable_records += chunk.read_errors;
        }
        report.unreadable_records += chunk.render_errors;
        report.records += chunk.render_errors + chunk.not_rewritten + chunk.records.len() as u64;
        index.report.not_rewritten += chunk.not_rewritten;
        let logs: Vec<u32> = chunk
            .names
            .into_iter()
            .map(|name| index.log(Some(name)))
            .collect();
        for found in chunk.records {
            let log = match found.name {
                Some(name) => {
                    let log = logs[name as usize];
                    if Some(log) == index.unknown {
                        index.report.past_log_limit += 1;
                    }
                    log
                }
                None => index.unknown_log(),
            };
            index.entries.push(Entry {
                log,
                generation: None,
                id: found.id,
                filetime: found.filetime,
                hash: found.hash,
                input: number,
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
    drop(parser);
    // A carve's chunks of lone records have all been read: it knows what it lost.
    report.carve = input.carve_losses();
    Ok(report)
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
        read_errors: 0,
        render_errors: 0,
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
                index.read_errors += 1;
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
                index.render_errors += 1;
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
        let name = log_name(&record, &naming).map(|name| {
            let next = index.names.len() as u32;
            *names.entry(name).or_insert_with_key(|name| {
                index.names.push(name.clone());
                next
            })
        });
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
    let LogFields {
        computer: Field::Text(computer),
        channel: Field::Text(channel),
    } = fields
    else {
        return None;
    };
    (computer.chars().count() <= MAX_NAME_LEN && channel.chars().count() <= MAX_NAME_LEN)
        .then_some(LogName { computer, channel })
}

/// The two fields that name a record's log.
struct LogFields {
    computer: Field,
    channel: Field,
}

/// The `Computer` and `Channel` fields of `tree`, a record's or a template's whose
/// substitutions are `values`; `None` when only the record's tree shows them.
fn log_name_in(tree: &IrTree<'_>, values: &[ValidatedValue<'_>]) -> Option<LogFields> {
    let absent = Some(LogFields {
        computer: Field::Absent,
        channel: Field::Absent,
    });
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
    let fields = LogFields {
        computer: named("Computer"),
        channel: named("Channel"),
    };
    match fields {
        LogFields {
            computer: Field::NeedsTree,
            ..
        }
        | LogFields {
            channel: Field::NeedsTree,
            ..
        } => None,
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
/// the records by log, generation and ID, with the records left out of each log last.
fn assign_generations(index: &mut Index) {
    let entries = &mut index.entries;
    // Of copies, the one from the most certain place is first, then the one in the first
    // input and chunk, so that the records kept of a log come from as few chunks as they can.
    entries.sort_unstable_by_key(|e| {
        (
            e.log,
            e.id,
            e.filetime,
            e.hash,
            e.source.priority(),
            e.input,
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
                &mut index.report.over_file_limit,
            );
        }
        // Numbered from 1 in the order of their first records' timestamps.
        let mut order: Vec<usize> = (0..generations.len()).collect();
        order.sort_by_key(|&g| (generations[g].first_filetime, g));
        let mut number = vec![NonZeroU32::MIN; generations.len()];
        for (n, &g) in order.iter().enumerate() {
            number[g] = generation_number(n);
        }
        for entry in log.iter_mut() {
            entry.generation = entry
                .generation
                .map(|placed| number[placed.get() as usize - 1]);
        }
    }
    // `None` sorts first: put the records left out after the others.
    entries.sort_unstable_by_key(|e| (e.log, e.generation.is_none(), e.generation, e.id));
}

/// The generation numbered `index + 1`.
fn generation_number(index: usize) -> NonZeroU32 {
    NonZeroU32::new(index as u32 + 1).expect("at most MAX_GENERATIONS")
}

/// Places records of one log with the same ID on generations, numbered from 1 by the index in
/// `generations` until [`assign_generations`] numbers them by time.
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
        if group[r].generation.is_none() && !taken[g] {
            taken[g] = true;
            group[r].generation = Some(generation_number(g));
        }
    }
    for entry in group.iter_mut() {
        if let Some(placed) = entry.generation {
            let generation = &mut generations[placed.get() as usize - 1];
            generation.last_id = entry.id;
            generation.last_filetime = entry.filetime;
        } else if generations.len() < MAX_GENERATIONS && *files < MAX_FILES {
            generations.push(Generation {
                last_id: entry.id,
                last_filetime: entry.filetime,
                first_filetime: entry.filetime,
            });
            entry.generation = Some(generation_number(generations.len() - 1));
            *files += 1;
        } else {
            *over_limit += 1;
        }
    }
}

/// The chunks of the inputs read again, the least recently used replaced first.
#[derive(Default)]
struct ChunkCache {
    slots: Vec<CachedChunk>,
    by_place: HashMap<ChunkPlace, usize>,
    clock: u64,
}

/// A chunk of an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ChunkPlace {
    input: u16,
    chunk: u64,
}

impl ChunkPlace {
    fn of(entry: &Entry) -> Self {
        ChunkPlace {
            input: entry.input,
            chunk: entry.chunk,
        }
    }
}

struct CachedChunk {
    place: ChunkPlace,
    data: Vec<u8>,
    used: u64,
}

impl ChunkCache {
    fn get(
        &mut self,
        inputs: &mut [Box<dyn Input + '_>],
        place: ChunkPlace,
    ) -> Result<&[u8], RebuildError> {
        self.clock += 1;
        if let Some(&at) = self.by_place.get(&place) {
            self.slots[at].used = self.clock;
            return Ok(&self.slots[at].data);
        }
        let input = &mut inputs[usize::from(place.input)];
        let data = read_chunk_bytes(input, place.chunk).map_err(|source| RebuildError::Read {
            input: usize::from(place.input),
            chunk: place.chunk,
            source,
        })?;
        let chunk = CachedChunk {
            place,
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
            self.by_place.remove(&self.slots[at].place);
            self.slots[at] = chunk;
            at
        };
        self.by_place.insert(place, at);
        Ok(&self.slots[at].data)
    }
}

/// The templates and names of the records of the chunk being written, read from the chunks of
/// the inputs; each template once, by its contents. They are kept only while that chunk is
/// written: a new chunk reads its records' templates again.
struct ChunkContext {
    templates: Vec<Template>,
    by_hash: HashMap<u64, Vec<TemplateIndex>>,
    /// The template at each definition offset of each chunk read, or why it can't be read.
    defs: HashMap<(ChunkPlace, u32), Result<TemplateIndex, Fail>>,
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

    fn add(&mut self, template: Template) -> TemplateIndex {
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
        const DEF: usize =
            std::mem::size_of::<((ChunkPlace, u32), Result<TemplateIndex, Fail>)>() + 8;
        const HASH: usize = std::mem::size_of::<(u64, Vec<usize>)>() + 8;
        self.template_bytes + self.defs.len() * DEF + self.by_hash.len() * HASH + self.names.bytes()
    }

    fn is_over(&self) -> bool {
        self.size() > self.limit
    }
}

/// Finds the templates of a record of the chunk at `place` where the chunk has them.
struct RecordTemplates<'a> {
    chunk: &'a [u8],
    place: ChunkPlace,
    context: &'a mut ChunkContext,
}

impl Templates for RecordTemplates<'_> {
    fn find(&mut self, request: &Request<'_>) -> Result<TemplateIndex, Fail> {
        let key = (self.place, request.def_offset);
        if let Some(&found) = self.context.defs.get(&key) {
            return found;
        }
        // No more: the record is written into a chunk of its own, or not at all.
        if self.context.is_over() {
            return Err("the templates of the chunk being written take too much memory");
        }
        let found = read_chunk_template(self.chunk, request.def_offset, &mut self.context.names)
            .map(|template| self.context.add(template))
            .map_err(|_| "a template definition can't be read");
        self.context.defs.insert(key, found);
        found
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
        place: ChunkPlace::of(entry),
        context,
    };
    let start = usize::from(entry.binxml_offset);
    let end = start + usize::from(entry.binxml_len);
    read_stream(Space::Chunk(chunk), start, end, false, &mut templates, 0)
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

/// The second pass: each generation of each log written as files.
fn write_logs<S: Sink>(
    inputs: &mut [Box<dyn Input + '_>],
    index: &mut Index,
    sink: &mut S,
    limits: Limits,
) -> Result<(), RebuildError> {
    let mut writer = LogWriter {
        inputs,
        cache: ChunkCache::default(),
        names: FileNames::default(),
        report: &mut index.report,
        limits,
    };
    let entries = std::mem::take(&mut index.entries);
    for log in entries.chunk_by(|a, b| a.log == b.log) {
        let name = index.logs[log[0].log as usize].clone();
        let mut naming = LogNaming {
            name,
            first_file: writer.report.files.len(),
            base: None,
            generations: 0,
        };
        // The records left out are last, without a generation.
        for generation in log
            .chunk_by(|a, b| a.generation == b.generation)
            .filter(|generation| generation[0].generation.is_some())
        {
            let mut part = FilePart {
                generation: None,
                part: NonZeroU32::MIN,
            };
            let mut rest = generation;
            let mut previous = None;
            while !rest.is_empty() {
                let (taken, last) =
                    writer.write_file(sink, &mut naming, &mut part, rest, previous)?;
                rest = &rest[taken..];
                previous = last;
                part.part = part.part.saturating_add(1);
            }
            if part.generation.is_none() {
                log::warn!(
                    "rebuild: none of the {} records of a generation of the log {:?} can be \
                     written: it has no file",
                    generation.len(),
                    naming
                        .name
                        .as_ref()
                        .map(|name| (&name.computer, &name.channel))
                );
                writer.report.generations_not_written += 1;
            }
        }
    }
    Ok(())
}

/// The files of one log being written: how they are named.
struct LogNaming {
    name: Option<LogName>,
    /// Where its files start in [`RebuildReport::files`].
    first_file: usize,
    /// The start of the names of its files, once one is written (see [`FileNames::base`]).
    base: Option<String>,
    /// How many of its generations have files so far.
    generations: u32,
}

/// Which file of a generation is being written: the generation's number, once it has a file,
/// and the part.
struct FilePart {
    generation: Option<NonZeroU32>,
    part: NonZeroU32,
}

/// What the second pass writes with.
struct LogWriter<'w, 'i> {
    inputs: &'w mut [Box<dyn Input + 'i>],
    cache: ChunkCache,
    names: FileNames,
    report: &'w mut RebuildReport,
    limits: Limits,
}

/// A file being written: begun with its first chunk, so that a generation none of whose
/// records can be written has no file.
struct OutFile<'s, S: Sink + 's> {
    state: OutState<'s, S>,
    /// Its name, once it is begun.
    name: String,
    chunks: u64,
    records: u64,
}

enum OutState<'s, S: Sink + 's> {
    NotBegun(&'s mut S),
    Begun(S::Pending<'s>),
    /// A write failed: the file was dropped, and so removed.
    Failed,
}

impl<'s, S: Sink + 's> OutFile<'s, S> {
    fn new(sink: &'s mut S) -> Self {
        OutFile {
            state: OutState::NotBegun(sink),
            name: String::new(),
            chunks: 0,
            records: 0,
        }
    }

    /// Writes the chunk that `chunk` holds, with its records numbered on from the last one's.
    /// `name` names the file when this is its first chunk.
    fn write(&mut self, chunk: ChunkWriter, name: impl FnOnce() -> String) -> io::Result<()> {
        let first_number = self.records + 1;
        self.records += chunk.records();
        let chunk = chunk.finish_numbered(first_number);
        // Dropped on an error: a file that is not committed is removed.
        let mut file = match std::mem::replace(&mut self.state, OutState::Failed) {
            OutState::Begun(file) => file,
            OutState::NotBegun(sink) => {
                self.name = name();
                let mut file = sink.begin(&self.name)?;
                // The file header, once the chunks are known.
                file.write_all(&[0; crate::evtx_parser::EVTX_FILE_HEADER_SIZE])?;
                file
            }
            OutState::Failed => return Err(io::Error::other("a write to the file failed")),
        };
        file.write_all(&chunk)?;
        self.state = OutState::Begun(file);
        self.chunks += 1;
        Ok(())
    }

    /// Writes the file header and commits the file. Gives whether there is a file.
    fn finish(self, next_record_id: u64) -> io::Result<bool> {
        let OutState::Begun(mut file) = self.state else {
            return Ok(false);
        };
        let header = file_header(self.chunks as usize, next_record_id, false);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.commit()?;
        Ok(true)
    }
}

/// The name of the next file of the log that `naming` names, of the generation and part that
/// `part` says. The log gets its base and the generation its number here: only a log and a
/// generation with a file have them.
fn next_file_name(names: &mut FileNames, naming: &mut LogNaming, part: &mut FilePart) -> String {
    let base = naming
        .base
        .get_or_insert_with(|| names.base(naming.name.as_ref()))
        .clone();
    let generation = *part.generation.get_or_insert_with(|| {
        naming.generations += 1;
        generation_number(naming.generations as usize - 1)
    });
    names.file(&base, generation, part.part)
}

impl LogWriter<'_, '_> {
    /// Writes `entries` (of one generation, in the order of their IDs) into one file, as many
    /// as fit in it, after the part whose last record was `previous`. Gives how many it took,
    /// and the last record written so far.
    fn write_file<S: Sink>(
        &mut self,
        sink: &mut S,
        naming: &mut LogNaming,
        part: &mut FilePart,
        entries: &[Entry],
        previous: Option<RecordPoint>,
    ) -> Result<(usize, Option<RecordPoint>), RebuildError> {
        let limits = self.limits;
        let write_err = |name: &str, source| RebuildError::Write {
            file: name.to_string(),
            source,
        };
        let mut out = OutFile::new(sink);
        let mut writer = ChunkWriter::new();
        let mut context = ChunkContext::new(limits.context);
        let mut first: Option<RecordPoint> = None;
        let mut last = previous;
        let mut missing = Vec::new();
        let mut sources = SourceCounts::default();
        let mut inputs: std::collections::BTreeMap<u16, u64> = Default::default();
        let mut too_large = 0;
        let mut taken = entries.len();
        'records: for (at, entry) in entries.iter().enumerate() {
            // Again when the chunk is full, or its templates take too much: into the next chunk.
            loop {
                let fresh = context.size() == 0;
                let chunk = self.cache.get(self.inputs, ChunkPlace::of(entry))?;
                let read = read_record_body(chunk, entry, &mut context);
                if context.is_over() {
                    // What this record and the ones before it read takes too much: the chunk
                    // is done, and the record is read again into the next.
                    context = ChunkContext::new(limits.context);
                    if fresh {
                        log::warn!(
                            "rebuild: record {} in chunk {} of input {} takes too much to write",
                            entry.id,
                            entry.chunk,
                            entry.input
                        );
                        self.report.not_rewritten += 1;
                        break;
                    }
                    if writer.is_empty() {
                        continue;
                    }
                    let full = std::mem::replace(&mut writer, ChunkWriter::new());
                    out.write(full, || next_file_name(&mut self.names, naming, part))
                        .map_err(|source| write_err(&out.name, source))?;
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
                            "rebuild: record {} in chunk {} of input {} can't be written again: \
                             {err}",
                            entry.id,
                            entry.chunk,
                            entry.input
                        );
                        self.report.not_rewritten += 1;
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
                            "rebuild: record {} in chunk {} of input {} does not fit in a chunk \
                             with its templates",
                            entry.id,
                            entry.chunk,
                            entry.input
                        );
                        too_large += 1;
                        context = ChunkContext::new(limits.context);
                        break;
                    }
                    Packed::Full(full) => {
                        out.write(full, || next_file_name(&mut self.names, naming, part))
                            .map_err(|source| write_err(&out.name, source))?;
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
                    timestamp: filetime_to_timestamp(entry.filetime)
                        .unwrap_or(Timestamp::UNIX_EPOCH),
                };
                if let Some(previous) = last
                    && entry.id > previous.event_record_id + 1
                {
                    missing.push(MissingRange {
                        previous,
                        next: point,
                    });
                }
                first.get_or_insert(point);
                last = Some(point);
                sources.add(entry.source);
                *inputs.entry(entry.input).or_default() += 1;
                break;
            }
        }
        if !writer.is_empty() {
            out.write(writer, || next_file_name(&mut self.names, naming, part))
                .map_err(|source| write_err(&out.name, source))?;
        }
        self.report.too_large += too_large;
        let (chunks, records, file_name) = (out.chunks, out.records, out.name.clone());
        let next_record_id = last.map_or(1, |last| last.event_record_id.saturating_add(1));
        let written = out
            .finish(next_record_id)
            .map_err(|source| write_err(&file_name, source))?;
        // A file that holds nothing is a valid log, but says nothing: none is written.
        let (true, Some(generation), Some(first), Some(last_point)) =
            (written, part.generation, first, last)
        else {
            return Ok((taken, last));
        };
        let generations = NonZeroU32::new(naming.generations).unwrap_or(generation);
        self.report.files.push(RebuiltFile {
            file_name,
            log: naming.name.clone(),
            generation,
            generations,
            part: part.part,
            records,
            chunks,
            first,
            last: last_point,
            missing,
            sources,
            inputs: inputs
                .into_iter()
                .map(|(input, records)| InputRecords {
                    input: usize::from(input),
                    records,
                })
                .collect(),
            too_large,
        });
        // The files of the log written before count this generation too.
        for file in self.report.files[naming.first_file..].iter_mut() {
            file.generations = generations;
        }
        Ok((taken, last))
    }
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
    /// The start of the names of the files of the log called `name` (`None` for the unknown
    /// log).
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

    /// The name of the file of the log whose base is `base` that holds part `part` of
    /// generation `generation`: the first generation's first part is called by the base.
    fn file(&mut self, base: &str, generation: NonZeroU32, part: NonZeroU32) -> String {
        let mut stem = base.to_string();
        if generation.get() > 1 {
            stem.push_str(&format!("_gen{generation}"));
        }
        if part.get() > 1 {
            stem.push_str(&format!("_part{part}"));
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

    fn security_log() -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/security.evtx");
        std::fs::read(path).unwrap()
    }

    #[test]
    fn an_entry_takes_56_bytes() {
        // The index holds one for each record found: the module docs say what it takes.
        assert_eq!(std::mem::size_of::<Entry>(), 56);
    }

    #[test]
    fn a_gap_between_two_parts_of_a_file_is_reported() {
        // The log written in parts of 2 chunks, without the records `gone`.
        let log = security_log();
        let parts = |gone: std::ops::Range<u64>| {
            let mut inputs: Vec<Box<dyn Input>> = vec![Box::new(EvtxInput(Cursor::new(&log)))];
            let mut index = Index::default();
            index_inputs(&mut inputs, &RebuildOptions::new(), &mut index).unwrap();
            index.entries.retain(|entry| !gone.contains(&entry.id));
            assign_generations(&mut index);
            let limits = Limits {
                chunks: 2,
                ..LIMITS
            };
            write_logs(&mut inputs, &mut index, &mut MemorySink::default(), limits).unwrap();
            let mut parts: Vec<RebuiltFile> = index
                .report
                .files
                .into_iter()
                .filter(|file| file.file_name.starts_with("Security_WIN-03DLIIOFRRA"))
                .collect();
            parts.sort_by_key(|file| file.part);
            parts
        };
        let whole = parts(0..0);
        assert!(whole.len() > 2);
        assert_eq!(whole[0].file_name, "Security_WIN-03DLIIOFRRA.evtx");
        assert_eq!(whole[1].file_name, "Security_WIN-03DLIIOFRRA_part2.evtx");
        let end = whole[0].last.event_record_id;
        // The records after the first part's last are gone: the second part says so.
        let parts = parts(end + 1..end + 51);
        assert_eq!(parts[0].last, whole[0].last);
        let gap = parts[1].missing[0];
        assert_eq!(gap.ids(), end + 1..=end + 50);
        assert_eq!(gap.count(), 50);
        assert_eq!(
            (gap.previous(), gap.next()),
            (parts[0].last, parts[1].first)
        );
        let missing: u64 = parts.iter().map(RebuiltFile::missing_records).sum();
        assert_eq!(missing, 50);
    }

    /// A sink whose files fail on their first write, and that counts the files begun and
    /// dropped without a commit.
    #[derive(Default)]
    struct FailingSink {
        begun: u32,
        dropped: std::rc::Rc<std::cell::Cell<u32>>,
    }

    struct FailingFile(std::rc::Rc<std::cell::Cell<u32>>);

    impl Write for FailingFile {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("the disk is full"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Seek for FailingFile {
        fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
            Ok(0)
        }
    }

    impl PendingFile for FailingFile {
        fn commit(self) -> io::Result<()> {
            panic!("a file that failed is not committed")
        }
    }

    impl Drop for FailingFile {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    impl Sink for FailingSink {
        type Pending<'s> = FailingFile;

        fn begin(&mut self, _: &str) -> io::Result<FailingFile> {
            self.begun += 1;
            Ok(FailingFile(self.dropped.clone()))
        }
    }

    #[test]
    fn a_file_whose_first_write_fails_is_dropped_without_a_commit() {
        // The design review's first claim: the file was begun, its header placeholder failed,
        // and the file was neither finished nor aborted, which left a `.partial` file behind.
        let mut sink = FailingSink::default();
        let inputs: Vec<Box<dyn Input>> = vec![Box::new(EvtxInput(Cursor::new(security_log())))];
        let failure = run(inputs, &RebuildOptions::new(), &mut sink, LIMITS).unwrap_err();
        assert!(matches!(failure.cause, RebuildError::Write { .. }));
        assert!(failure.completed.is_empty());
        assert_eq!(sink.begun, 1);
        assert_eq!(sink.dropped.get(), 1);
    }

    #[test]
    fn a_staged_file_that_fails_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let mut file = StagedFile::create(&out, "a.evtx").unwrap();
        file.write_all(b"half").unwrap();
        drop(file);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_staged_file_does_not_replace_one_that_appears_meanwhile() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let mut file = StagedFile::create(&out, "a.evtx").unwrap();
        file.write_all(b"new").unwrap();
        std::fs::write(dir.path().join("a.evtx"), b"theirs").unwrap();
        let err = file.commit().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"theirs");
        // Its staged copy is gone.
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let out = out.existing_files(ExistingFiles::Replace);
        let mut file = StagedFile::create(&out, "a.evtx").unwrap();
        file.write_all(b"new").unwrap();
        file.commit().unwrap();
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_protected_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.evtx");
        std::fs::write(&input, b"evidence").unwrap();
        std::fs::hard_link(&input, dir.path().join("a.evtx")).unwrap();
        let out = OutputDir::new(dir.path())
            .existing_files(ExistingFiles::Replace)
            .protect(&input);
        assert!(StagedFile::create(&out, "a.evtx").is_err());
        assert!(StagedFile::create(&out, "b.evtx").is_ok());
        assert_eq!(std::fs::read(&input).unwrap(), b"evidence");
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
        generations: u32,
        parts: u32,
    ) -> Vec<String> {
        let name = LogName {
            computer: computer.to_string(),
            channel: "Security".to_string(),
        };
        let base = names.base(Some(&name));
        let mut files = Vec::new();
        for generation in 1..=generations {
            for part in 1..=parts {
                let number = |n| NonZeroU32::new(n).unwrap();
                files.push(names.file(&base, number(generation), number(part)));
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
                "Security_PC.evtx",
                "Security_PC_part2.evtx",
                "Security_PC_gen2.evtx",
                "Security_PC_gen2_part2.evtx"
            ]
        );
        assert_eq!(
            names_of(&mut names, "pc", 2, 2),
            [
                "Security_pc~2.evtx",
                "Security_pc~2_part2.evtx",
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
        assert_eq!(names_of(&mut names, "PC", 2, 2)[2], "Security_PC_gen2.evtx");
        assert_eq!(
            names_of(&mut names, "PC_gen2", 1, 2),
            ["Security_PC_gen2~2.evtx", "Security_PC_gen2~2_part2.evtx"]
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
            names_of(&mut names, "PC_gen2", 1, 1),
            ["Security_PC_gen2.evtx"]
        );
        assert_eq!(
            names_of(&mut names, "PC_part2", 1, 1),
            ["Security_PC_part2.evtx"]
        );
        assert_eq!(
            names_of(&mut names, "PC", 2, 2),
            [
                "Security_PC~2.evtx",
                "Security_PC~2_part2.evtx",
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
