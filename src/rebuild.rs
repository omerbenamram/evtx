//! Rebuilds event logs. Records read from EVTX files and carves are deduplicated, grouped by
//! log, and written out as new, valid EVTX files, together with a report of what was written and
//! what was lost.
//!
//! [`Rebuild`] takes one or more inputs: EVTX files, which can be damaged ([`EvtxInput`]), and
//! carves ([`CarveInput`]). It reads every record the parser yields from them, sorts the records
//! into the logs that they name, drops copies, and writes each log as EVTX files that Event
//! Viewer and other EVTX tools open: into a directory ([`Rebuild::write_to`]) or into memory
//! ([`Rebuild::write_to_memory`]).
//!
//! # Logs, generations and files
//!
//! - A *log* is a channel on a computer: the `Channel` and `Computer` elements of a record's
//!   `System` element, as the parser renders them. A record that does not name both as plain
//!   text goes to the unknown log. So does a record of a log first seen after 4,096 others
//!   ([`RebuiltLog::past_log_limit`] counts those).
//! - A log that was cleared, or archived and started again, reuses its record IDs. The rebuild
//!   infers such *generations* from the records: within a log, records are taken in the order
//!   of their IDs, and a record goes on the generation that it continues (whose last ID is the
//!   one before its own), else on the one whose last timestamp is nearest to its own. Records
//!   with the same ID go on different generations, and one that no generation takes starts a
//!   new one. Generations whose IDs do not overlap are not told apart: they are one generation,
//!   with the IDs between them missing.
//! - Each generation is a file. The first, by the timestamp of its first record, is named
//!   `<channel>_<computer>.evtx` (`/` in the channel becomes `%4`, as Windows names its logs),
//!   later ones `_gen2`, `_gen3` and on, and the unknown log `unknown-log.evtx`. A generation
//!   that needs more than 65,535 chunks goes on in parts: `_part2` and on. When two logs would
//!   get the same name (compared without case), the second gets `~2` after its channel and
//!   computer in all of its file names.
//! - Two records of a log with the same ID and timestamp that render the same are one record
//!   found twice, in one input or in several. Only one copy is written. A copy from an intact
//!   chunk is preferred, then one from a compressed chunk, then chunk slack, then a lone record;
//!   ties go to the earliest input and chunk. [`InputReport::duplicates`] counts the copies
//!   dropped, and [`RebuiltFile::found_in`] counts the written records by the kinds of input
//!   that contained a copy.
//!
//! # File contents
//!
//! A file contains the records of its generation in the order of their IDs, in as few chunks
//! as they fit in. The event record IDs are kept; the record numbers in each chunk header start
//! at 1 in each file. Each record renders as the parser renders it in its input. The chunks and
//! the file header are valid, and their CRC32s match. The BinXML of each record is re-encoded,
//! with the names and template definitions that it uses, so its bytes can differ from the
//! input's. Each file header names format version 3.1, and a file has as many chunks as it
//! needs, not the size that the log was set to.
//!
//! # Losses
//!
//! Every record that the parser yields from an input is either in a file, dropped as a copy,
//! or counted once in that input's [`Losses`]: it could not be read or rendered, it could not
//! be re-encoded without changing how it renders, it does not fit in a chunk with its
//! templates, or it is past the limit of files. For a carve, the losses also count the lone
//! records that the carve left out, and [`InputReport::unreadable_bytes`] counts the source
//! bytes that could not be read. An input that cannot be opened is a loss of that input alone
//! ([`InputReport::error`]). [`RebuildReport::is_incomplete`] returns whether anything was
//! lost.
//!
//! The record IDs missing from a file are listed in [`RebuiltFile::missing`]. Each range of
//! missing IDs comes with the records on either side of it. Their timestamps are what the
//! surviving records contain, not bounds on when the missing events were written: a clock can
//! be set back.
//!
//! # Writing to a directory
//!
//! [`Rebuild::write_to`] reserves the name of each file before it writes it, writes the file
//! under a temporary name in the same directory, `<name>.<random>.partial`, and renames it over
//! the reserved name once it is complete (see [`OutputDir`]). It writes a report,
//! [`REPORT_FILE_NAME`], whether the rebuild succeeds or fails: after a failure the report
//! contains the error and lists only the files that are complete.
//!
//! # Example
//!
//! ```no_run
//! use evtx::carve::CarvedEvtx;
//! use evtx::rebuild::{CarveInput, OutputDir, Rebuild};
//! use std::fs::File;
//!
//! let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
//! let report = Rebuild::new()
//!     .input(CarveInput::new("disk.img", &mut carved))
//!     .write_to(&OutputDir::new("rebuilt"))?;
//! for log in &report.logs {
//!     for file in &log.files {
//!         eprintln!("{}: {} records", file.file_name, file.records);
//!         for gap in &file.missing {
//!             eprintln!("  missing {:?}", gap.ids());
//!         }
//!     }
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::hash::{BuildHasher, Hash, Hasher};
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use serde::{Serialize, Serializer};

use crate::binxml::compiled::ChunkBudget;
use crate::binxml::ir::{RecordContent, ValidatedValue};
use crate::binxml::value_variant::BinXmlValue;
use crate::carve::{CarvedEvtx, ChunkOrigin, LeftOut, LoneLoss, LoneRecordLosses};
use crate::err::{EvtxError, Result as EvtxResult};
use crate::evtx_chunk::EvtxChunkData;
use crate::evtx_parser::{
    EvtxParser, ReadSeek, chunk_from_bytes, chunk_pipeline_over, read_chunk_bytes,
};
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC, EvtxRecord};
use crate::model::ir::{Element, IrTree, Node};
use crate::mta::{Source, source, text};
use crate::rewrite::{
    ChunkWriter, Fail, Names, Packed, RecordToWrite, Request, Space, Template, TemplateIndex,
    Templates, Tok, file_header, heap_size, read_chunk_template, read_stream,
};
use crate::utils::bytes;
use crate::utils::windows::filetime_to_timestamp;
use crate::{AnsiCodec, EvtxChunk, ParserSettings, Timestamp};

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
/// How many inputs given as paths or as functions that open them are open at once while the
/// logs are written.
const OPEN_INPUTS: usize = 64;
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

/// The name of the report that [`Rebuild::write_to`] writes into its directory.
pub const REPORT_FILE_NAME: &str = "rebuild-report.json";

/// Where a record that went into a rebuilt file was found. Of copies of one record, the one
/// found in the first kind of place is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum RecordSource {
    Chunk,
    CompressedChunk,
    Slack,
    LoneRecord,
}

/// The number of records of a file found in each kind of place.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct SourceCounts {
    /// Records in a chunk: a chunk of an EVTX file, or a chunk carved uncompressed.
    pub chunk: u64,
    /// Records in a chunk that a carve decoded from NTFS-compressed data.
    pub compressed_chunk: u64,
    /// Records in the slack of a chunk, past its records ([`Rebuild::recover_records`]).
    pub slack: u64,
    /// Records outside every chunk that a carve found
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

/// The number of written records, by the kinds of input that contained a copy of each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct FoundIn {
    /// Records found only in EVTX inputs.
    pub evtx_only: u64,
    /// Records found only in carves.
    pub carve_only: u64,
    /// Records found both in an EVTX input and in a carve.
    pub both: u64,
}

impl FoundIn {
    fn add(&mut self, flags: u8) {
        match flags & (FROM_EVTX | FROM_CARVE) {
            FROM_EVTX => self.evtx_only += 1,
            FROM_CARVE => self.carve_only += 1,
            _ => self.both += 1,
        }
    }

    fn add_all(&mut self, other: FoundIn) {
        self.evtx_only += other.evtx_only;
        self.carve_only += other.carve_only;
        self.both += other.both;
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

/// A range of record IDs that a rebuilt file does not contain, between two records that it
/// contains. It serializes with its first and last ID and its count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingRange {
    previous: RecordPoint,
    next: RecordPoint,
}

impl MissingRange {
    /// Returns the missing IDs.
    pub fn ids(&self) -> RangeInclusive<u64> {
        self.previous.event_record_id + 1..=self.next.event_record_id - 1
    }

    /// Returns the number of missing IDs.
    pub fn count(&self) -> u64 {
        self.next.event_record_id - self.previous.event_record_id - 1
    }

    /// Returns the record with the ID before the range. In a part of a file after the first,
    /// the range before its first record follows the last record of the previous part.
    pub fn previous(&self) -> RecordPoint {
        self.previous
    }

    /// Returns the record with the ID after the range.
    pub fn next(&self) -> RecordPoint {
        self.next
    }
}

impl Serialize for MissingRange {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Json {
            first_id: u64,
            last_id: u64,
            count: u64,
            previous: RecordPoint,
            next: RecordPoint,
        }
        // Destructured in full, so that a new field can't be left out.
        let MissingRange { previous, next } = *self;
        Json {
            first_id: *self.ids().start(),
            last_id: *self.ids().end(),
            count: self.count(),
            previous,
            next,
        }
        .serialize(serializer)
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

/// The number of records of a file that came from one input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RecordsFromInput {
    /// The input, by its index in [`RebuildReport::inputs`].
    pub input: usize,
    /// The number of records written from it.
    pub records: u64,
}

/// A file that a rebuild wrote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RebuiltFile {
    /// The file's name, which is safe on any file system.
    pub file_name: String,
    /// The generation of its log that it contains, numbered from 1 in the order of their first
    /// records' timestamps, counting only those that have files.
    pub generation: NonZeroU32,
    /// The part of its generation that it contains: a generation of more than 65,535 chunks
    /// goes on in another file.
    pub part: NonZeroU32,
    /// The number of records in the file.
    pub records: u64,
    /// The number of chunks in the file.
    pub chunks: u64,
    /// Its first record, by ID.
    pub first: RecordPoint,
    /// Its last record, by ID.
    pub last: RecordPoint,
    /// The ranges of record IDs missing between its first record and its last, and, in a part
    /// after the first, between the last record of the previous part and its first. For the
    /// unknown log, whose records can come from many logs, they mean little.
    pub missing: Vec<MissingRange>,
    /// The number of its records found in each kind of place.
    pub sources: SourceCounts,
    /// The number of its records by the kinds of input that contained a copy of each.
    pub found_in: FoundIn,
    /// The number of its records written from each input, for the inputs that it has records
    /// from, in the order of the inputs.
    pub from_inputs: Vec<RecordsFromInput>,
}

impl RebuiltFile {
    /// Returns the number of record IDs missing from the file, in all ranges.
    pub fn missing_records(&self) -> u64 {
        self.missing.iter().map(MissingRange::count).sum()
    }
}

/// A log and the files written for it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuiltLog {
    /// The log, or `None` for the unknown log.
    pub log: Option<LogName>,
    /// The files written, in the order of their generations and parts.
    pub files: Vec<RebuiltFile>,
    /// The number of generations none of whose records could be written: they have no file,
    /// and no number among the log's generations. Their records are counted among the losses of
    /// their inputs.
    pub generations_not_written: u64,
    /// For the unknown log: the number of its records that name a log, but a log first seen
    /// after 4,096 others. Zero for any other log.
    pub past_log_limit: u64,
}

impl RebuiltLog {
    /// Returns the number of generations that have files.
    pub fn generations(&self) -> u32 {
        self.files
            .iter()
            .map(|file| file.generation.get())
            .max()
            .unwrap_or(0)
    }

    /// Returns the number of records written, by the kinds of input that contained a copy.
    pub fn found_in(&self) -> FoundIn {
        let mut found_in = FoundIn::default();
        for file in &self.files {
            found_in.add_all(file.found_in);
        }
        found_in
    }
}

impl Serialize for RebuiltLog {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Json<'a> {
            log: &'a Option<LogName>,
            generations: u32,
            files: &'a [RebuiltFile],
            generations_not_written: u64,
            past_log_limit: u64,
        }
        // Destructured in full, so that a new field can't be left out.
        let RebuiltLog {
            log,
            files,
            generations_not_written,
            past_log_limit,
        } = self;
        Json {
            log,
            generations: self.generations(),
            files,
            generations_not_written: *generations_not_written,
            past_log_limit: *past_log_limit,
        }
        .serialize(serializer)
    }
}

/// The kind of an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum InputKind {
    /// An EVTX file ([`EvtxInput`]).
    Evtx,
    /// A carve ([`CarveInput`]).
    Carve,
}

/// The number of records that an input contained but that no file contains, by reason. Each
/// record is counted once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Losses {
    /// Records that the parser could not read or render. A run of records that it could not
    /// read counts once.
    pub unreadable: u64,
    /// Records that could not be re-encoded without changing how they render: a name, a
    /// template definition or a BinXML value that they use could not be read to be written
    /// again, or the input changed between the rebuild's two reads of it.
    pub not_rewritten: u64,
    /// Records too large for a chunk with their templates and names.
    pub too_large: u64,
    /// Records left out because their log had 128 generations already, or all logs had
    /// 16,384 between them.
    pub over_file_limit: u64,
    /// Lone records that the carve found but left out of its chunks.
    pub lone_records: LoneRecordLosses,
}

impl Losses {
    /// Returns the number of records lost, for all reasons.
    pub fn total(&self) -> u64 {
        self.unreadable
            + self.not_rewritten
            + self.too_large
            + self.over_file_limit
            + self.lone_records.total()
    }
}

/// Why a record is lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loss {
    Unreadable,
    NotRewritten,
    TooLarge,
    OverFileLimit,
    LoneRecord(LoneLoss),
}

/// The number of records found in one chunk of a carve's virtual file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CarvedChunkRecords {
    /// The chunk's number in the virtual file: see
    /// [`CarvedEvtx::chunk_origins`](crate::carve::CarvedEvtx::chunk_origins).
    pub chunk: u64,
    /// The number of records that the parser found in the chunk, including those dropped as
    /// copies and those lost when the files were written.
    pub records: u64,
    /// The number of those records of which no EVTX input contained a copy.
    pub only_in_carves: u64,
}

/// What a rebuild read from one input, and what it lost there.
///
/// Its counts balance: `records == written + duplicates + losses.total()`. In the report of a
/// rebuild that stopped ([`RebuildError::report`]), `written` counts only the records in files
/// that are complete, so the records that were not written yet are in none of the counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct InputReport {
    /// The label given to the input: for an input given by its path, the path.
    pub label: String,
    /// The kind of input.
    pub kind: InputKind,
    /// Why the input could not be read at all, or `None`.
    pub error: Option<String>,
    /// Whether the input's file header could not be read. An EVTX file's chunks are at fixed
    /// offsets after its header, so they were read anyway; the header contains no records.
    pub damaged_file_header: bool,
    /// The number of records found in the input: the records that the parser yielded from
    /// its chunks, and the lone records that a carve left out.
    pub records: u64,
    /// The number of its records written into a file.
    pub written: u64,
    /// The number of its records dropped as copies of a record of this or another input.
    pub duplicates: u64,
    /// Its records that no file contains, by reason.
    pub losses: Losses,
    /// The number of chunks that the parser could not read: their records are lost, and are
    /// not counted in `records`.
    pub unreadable_chunks: u64,
    /// For a carve: the number of source bytes that could not be read
    /// ([`CarvedEvtx::unreadable_bytes`](crate::carve::CarvedEvtx::unreadable_bytes)).
    pub unreadable_bytes: u64,
    /// For a carve, when the rebuild was asked for it ([`Rebuild::chunk_provenance`]): the
    /// number of records found in each chunk of its virtual file that contains any, in the
    /// order of the chunks. Otherwise empty, and left out of the JSON.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<CarvedChunkRecords>,
}

impl InputReport {
    fn new(label: String, kind: InputKind) -> Self {
        InputReport {
            label,
            kind,
            error: None,
            damaged_file_header: false,
            records: 0,
            written: 0,
            duplicates: 0,
            losses: Losses::default(),
            unreadable_chunks: 0,
            unreadable_bytes: 0,
            chunks: Vec::new(),
        }
    }

    /// Returns `true` if the input contained something that no file contains.
    pub fn is_incomplete(&self) -> bool {
        self.error.is_some()
            || self.losses.total() > 0
            || self.unreadable_chunks > 0
            || self.unreadable_bytes > 0
    }

    /// Counts `count` records lost for `loss`, and logs why.
    fn lose(&mut self, loss: Loss, count: u64, why: impl fmt::Display) {
        if count == 0 {
            return;
        }
        let losses = &mut self.losses;
        match loss {
            Loss::Unreadable => losses.unreadable += count,
            Loss::NotRewritten => losses.not_rewritten += count,
            Loss::TooLarge => losses.too_large += count,
            Loss::OverFileLimit => losses.over_file_limit += count,
            Loss::LoneRecord(loss) => {
                for _ in 0..count {
                    losses.lone_records.add(loss);
                }
            }
        }
        // A carve logs its own lone records.
        if !matches!(loss, Loss::LoneRecord(_)) {
            log::warn!("rebuild: {}: {why}", self.label);
        }
    }

    /// Counts the lone records that a carve left out of a chunk: found, and lost.
    fn lose_left_out(&mut self, left_out: &[LeftOut]) {
        for left_out in left_out {
            self.records += 1;
            self.lose(Loss::LoneRecord(left_out.loss), 1, "");
        }
    }
}

/// What a rebuild wrote, and what it lost.
///
/// It serializes with two computed fields after its own: `records_left_out` and `incomplete`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuildReport {
    /// The logs, in the order of their first files' names.
    pub logs: Vec<RebuiltLog>,
    /// Each input, in the order given.
    pub inputs: Vec<InputReport>,
}

impl RebuildReport {
    /// Returns an iterator over the files written, log by log.
    pub fn files(&self) -> impl Iterator<Item = &RebuiltFile> {
        self.logs.iter().flat_map(|log| &log.files)
    }

    /// Returns the number of records that the inputs contained but no file contains, counting
    /// each record once.
    pub fn records_left_out(&self) -> u64 {
        self.inputs.iter().map(|input| input.losses.total()).sum()
    }

    /// Returns the number of copies of records that were dropped.
    pub fn duplicates(&self) -> u64 {
        self.inputs.iter().map(|input| input.duplicates).sum()
    }

    /// Returns `true` if an input contained something that no file contains (see
    /// [`InputReport::is_incomplete`]).
    pub fn is_incomplete(&self) -> bool {
        self.inputs.iter().any(InputReport::is_incomplete)
    }

    /// The report as `write_to` writes it: with the error that stopped the rebuild, if one did.
    fn to_json(&self, error: Option<&RebuildError>) -> ReportJson<'_> {
        // Destructured in full, so that a new field can't be left out.
        let RebuildReport { logs, inputs } = self;
        ReportJson {
            logs,
            inputs,
            records_left_out: self.records_left_out(),
            incomplete: self.is_incomplete(),
            error: error.map(|error| error_chain(&error.kind)),
        }
    }
}

/// [`RebuildReport`] as it serializes.
#[derive(Serialize)]
struct ReportJson<'a> {
    logs: &'a [RebuiltLog],
    inputs: &'a [InputReport],
    records_left_out: u64,
    incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Serialize for RebuildReport {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json(None).serialize(serializer)
    }
}

/// A rebuild that stopped, with the report of what it had done: its logs list only the files
/// that are complete.
#[derive(Debug, thiserror::Error)]
#[error("the rebuild stopped after it wrote {} files", report.files().count())]
#[non_exhaustive]
pub struct RebuildError {
    /// Why the rebuild stopped.
    #[source]
    pub kind: RebuildErrorKind,
    /// What the rebuild had done when it stopped.
    pub report: Box<RebuildReport>,
}

/// Why a rebuild stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RebuildErrorKind {
    /// An input that was read once could not be opened again to write its records.
    #[error("failed to open the input `{input}` again")]
    Open {
        /// The input's label.
        input: String,
        #[source]
        source: io::Error,
    },
    /// A chunk that the first read of an input yielded could not be read again to write its
    /// records.
    #[error("failed to read chunk {chunk} of the input `{input}` again")]
    Read {
        /// The input's label.
        input: String,
        /// The chunk's number in the input.
        chunk: u64,
        #[source]
        source: io::Error,
    },
    /// The output directory could not be created.
    #[error("failed to create the directory {}", path.display())]
    CreateDir {
        /// The directory.
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A file could not be created or written.
    #[error("failed to write {}", path.display())]
    Write {
        /// The file.
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// The rebuild was given more inputs than it takes: 65,536.
    #[error("a rebuild takes at most {MAX_INPUTS} inputs")]
    TooManyInputs,
}

/// What to do when an output file already exists.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum OnExisting {
    /// Fail, and leave the file as it was.
    #[default]
    Fail,
    /// Replace the file, unless it is one that [`OutputDir::protect`] names.
    Replace,
}

/// A directory to write rebuilt files into, and what may happen to the files there.
///
/// Each file is written in three steps. First its name is reserved: with [`OnExisting::Fail`],
/// an empty file is created under it, which fails if the name is taken, in one step on every
/// file system; with [`OnExisting::Replace`], an empty file is created unless one is there.
/// Then the file is written under a temporary name in the directory,
/// `<name>.<random>.partial`. Last, that file is renamed over the reserved name, which
/// replaces it in one step on Unix and Windows. A file that fails before then is removed, with
/// its reservation. A process killed while it writes a file leaves the `.partial` file, and an
/// empty file under the reserved name or the file that was to be replaced: never part of a
/// log under the log's name.
#[derive(Debug, Clone)]
pub struct OutputDir {
    path: PathBuf,
    on_existing: OnExisting,
    protected: Vec<PathBuf>,
}

impl OutputDir {
    /// Creates a description of the directory at `path`, which is created when the first file
    /// is written if it does not exist. Existing files are not replaced
    /// ([`OnExisting::Fail`]).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        OutputDir {
            path: path.into(),
            on_existing: OnExisting::Fail,
            protected: Vec::new(),
        }
    }

    /// Sets what to do when an output file already exists.
    pub fn on_existing(mut self, on_existing: OnExisting) -> Self {
        self.on_existing = on_existing;
        self
    }

    /// Adds files that are never replaced, under any of their names (a hard link, another
    /// spelling), such as the source of a carve. The paths of [`EvtxInput::path`] inputs are
    /// protected without this.
    pub fn protect<P: Into<PathBuf>>(mut self, paths: impl IntoIterator<Item = P>) -> Self {
        self.protected.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Returns the directory's path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes `value` as JSON into the file `name` in the directory, as the rebuilt files are
    /// written: under the same policy for existing files, never over a protected file, and
    /// renamed into place once complete. Returns the file's path.
    ///
    /// # Errors
    ///
    /// Fails if `name` is not a single file name, if the file exists and may not be replaced,
    /// or if it cannot be written.
    pub fn write_json(&self, name: &str, value: &impl Serialize) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.path)?;
        let mut publisher = Publisher::new(self, &[])?;
        let file = publisher.begin(name)?;
        publisher.write_json(file, value)
    }
}

/// An input of a rebuild: an [`EvtxInput`] or a [`CarveInput`]. This trait is sealed: no other
/// type implements it.
pub trait RebuildInput<'a>: sealed::Sealed<'a> {}

mod sealed {
    /// Turns an input into what the rebuild reads.
    pub trait Sealed<'a> {
        fn into_input(self) -> super::Input<'a>;
    }
}

/// An EVTX file to rebuild the logs of: an open reader, a path, or a function that opens it.
///
/// A path or a function is opened when the rebuild reads the input, and closed after; at most
/// 64 of them are open at once while the files are written. So a rebuild of thousands of
/// inputs does not hold thousands of files open.
///
/// The file can be damaged. If its file header cannot be read, its chunks are read anyway at
/// their fixed offsets after the header, and its [`InputReport::damaged_file_header`] is set.
pub struct EvtxInput<'a> {
    label: String,
    open: Opener<'a>,
    path: Option<PathBuf>,
}

impl fmt::Debug for EvtxInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvtxInput")
            .field("label", &self.label)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// How an EVTX input is read: kept open, or opened when needed.
enum Opener<'a> {
    Reader(Box<dyn ReadSeek + 'a>),
    Open(Box<dyn FnMut() -> io::Result<Box<dyn ReadSeek + 'a>> + 'a>),
}

impl<'a> EvtxInput<'a> {
    /// Creates an input that reads the file at `path`, labelled with the path. The rebuild
    /// never replaces the file (see [`OutputDir::protect`]).
    pub fn path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let open = path.clone();
        EvtxInput {
            label: path.display().to_string(),
            open: Opener::Open(Box::new(move || {
                let file: Box<dyn ReadSeek> = Box::new(File::open(&open)?);
                Ok(file)
            })),
            path: Some(path),
        }
    }

    /// Creates an input that reads `reader`, which stays open until the rebuild ends.
    pub fn reader<R: Read + Seek + 'a>(label: impl Into<String>, reader: R) -> Self {
        EvtxInput {
            label: label.into(),
            open: Opener::Reader(Box::new(reader)),
            path: None,
        }
    }

    /// Creates an input that `open` opens each time the rebuild reads it.
    ///
    /// ```no_run
    /// use evtx::rebuild::{EvtxInput, OutputDir, Rebuild};
    /// use std::io::Cursor;
    ///
    /// // For example, a log read from the clusters of a disk image.
    /// fn read_clusters(id: u32) -> std::io::Result<Cursor<Vec<u8>>> {
    ///     # unimplemented!()
    /// }
    /// let mut rebuild = Rebuild::new();
    /// for id in 0..5000 {
    ///     rebuild = rebuild.input(EvtxInput::open_with(format!("file {id}"), move || {
    ///         read_clusters(id)
    ///     }));
    /// }
    /// let report = rebuild.write_to(&OutputDir::new("rebuilt"))?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open_with<F, R>(label: impl Into<String>, mut open: F) -> Self
    where
        F: FnMut() -> io::Result<R> + 'a,
        R: Read + Seek + 'a,
    {
        EvtxInput {
            label: label.into(),
            open: Opener::Open(Box::new(move || {
                let reader: Box<dyn ReadSeek + 'a> = Box::new(open()?);
                Ok(reader)
            })),
            path: None,
        }
    }
}

impl<'a> RebuildInput<'a> for EvtxInput<'a> {}

impl<'a> sealed::Sealed<'a> for EvtxInput<'a> {
    fn into_input(self) -> Input<'a> {
        let (reader, open) = match self.open {
            Opener::Reader(reader) => (Some(reader), None),
            Opener::Open(open) => (None, Some(open)),
        };
        Input {
            label: self.label,
            path: self.path,
            source: InputSource::Evtx { reader, open },
        }
    }
}

/// A carve to rebuild the logs of: one made already, or a function that makes it. Its records
/// count as found where the carve found them, and its input report includes what the carve
/// lost.
pub struct CarveInput<'a> {
    label: String,
    carve: CarveSlot<'a>,
}

impl fmt::Debug for CarveInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarveInput")
            .field("label", &self.label)
            .finish_non_exhaustive()
    }
}

impl<'a> CarveInput<'a> {
    /// Creates an input that reads the chunks and lone records of `carved`.
    pub fn new<R: Read + Seek + 'a>(
        label: impl Into<String>,
        carved: &'a mut CarvedEvtx<R>,
    ) -> Self {
        CarveInput {
            label: label.into(),
            carve: CarveSlot::Borrowed(carved),
        }
    }

    /// Creates an input that `carve` makes when the rebuild first reads it, and that the
    /// rebuild keeps until it ends. If `carve` fails, the input is reported as one that could
    /// not be read ([`InputReport::error`]), and the other inputs are rebuilt.
    ///
    /// ```no_run
    /// use evtx::carve::CarvedEvtx;
    /// use evtx::rebuild::{CarveInput, OutputDir, Rebuild};
    /// use std::fs::File;
    ///
    /// let report = Rebuild::new()
    ///     .input(CarveInput::open_with("disk.img", || CarvedEvtx::new(File::open("disk.img")?)))
    ///     .write_to(&OutputDir::new("rebuilt"))?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn open_with<F, R>(label: impl Into<String>, carve: F) -> Self
    where
        F: FnOnce() -> io::Result<CarvedEvtx<R>> + 'a,
        R: Read + Seek + 'a,
    {
        CarveInput {
            label: label.into(),
            carve: CarveSlot::Pending(Box::new(move || {
                let carved: Box<dyn Carve + 'a> = Box::new(carve()?);
                Ok(carved)
            })),
        }
    }
}

/// The carve of a [`CarveInput`], once it is made.
enum CarveSlot<'a> {
    Borrowed(&'a mut dyn Carve),
    Owned(Box<dyn Carve + 'a>),
    Pending(Box<dyn FnOnce() -> io::Result<Box<dyn Carve + 'a>> + 'a>),
    Failed,
}

impl<'a> CarveSlot<'a> {
    /// The carve, if it is made.
    fn get(&mut self) -> Option<&mut (dyn Carve + 'a)> {
        match self {
            CarveSlot::Borrowed(carve) => Some(&mut **carve),
            CarveSlot::Owned(carve) => Some(&mut **carve),
            CarveSlot::Pending(_) | CarveSlot::Failed => None,
        }
    }

    /// The carve, made now if it is not yet.
    fn open(&mut self) -> io::Result<&mut (dyn Carve + 'a)> {
        if let CarveSlot::Pending(_) = self {
            let CarveSlot::Pending(make) = std::mem::replace(self, CarveSlot::Failed) else {
                return Err(io::Error::other("the carve was lost"));
            };
            *self = CarveSlot::Owned(make()?);
        }
        self.get()
            .ok_or_else(|| io::Error::other("the carve could not be made"))
    }
}

impl<'a> RebuildInput<'a> for CarveInput<'a> {}

impl<'a> sealed::Sealed<'a> for CarveInput<'a> {
    fn into_input(self) -> Input<'a> {
        Input {
            label: self.label,
            path: None,
            source: InputSource::Carve(self.carve),
        }
    }
}

/// What the rebuild needs of a carve.
trait Carve {
    fn read_chunk(&mut self, index: usize) -> io::Result<crate::carve::ChunkRead>;
    /// Where the records of each chunk were found, unless they are in its slack.
    fn chunk_sources(&self) -> Vec<RecordSource>;
    fn unreadable_bytes(&self) -> u64;
    fn planning_losses(&self) -> LoneRecordLosses;
}

impl<R: Read + Seek> Carve for CarvedEvtx<R> {
    fn read_chunk(&mut self, index: usize) -> io::Result<crate::carve::ChunkRead> {
        CarvedEvtx::read_chunk(self, index)
    }

    fn chunk_sources(&self) -> Vec<RecordSource> {
        self.chunk_origins()
            .map(|origin| match origin {
                ChunkOrigin::Carved(chunk) if chunk.compression.is_some() => {
                    RecordSource::CompressedChunk
                }
                ChunkOrigin::Carved(_) => RecordSource::Chunk,
                ChunkOrigin::LoneRecords => RecordSource::LoneRecord,
            })
            .collect()
    }

    fn unreadable_bytes(&self) -> u64 {
        CarvedEvtx::unreadable_bytes(self)
    }

    fn planning_losses(&self) -> LoneRecordLosses {
        CarvedEvtx::planning_losses(self)
    }
}

/// An input, as the rebuild reads it.
#[doc(hidden)]
pub struct Input<'a> {
    label: String,
    /// The file to protect, for an input given by its path.
    path: Option<PathBuf>,
    source: InputSource<'a>,
}

enum InputSource<'a> {
    Evtx {
        /// The reader, while it is open.
        reader: Option<Box<dyn ReadSeek + 'a>>,
        /// What opens it, unless it stays open.
        open: Option<Box<dyn FnMut() -> io::Result<Box<dyn ReadSeek + 'a>> + 'a>>,
    },
    Carve(CarveSlot<'a>),
}

impl<'a> Input<'a> {
    fn kind(&self) -> InputKind {
        match self.source {
            InputSource::Evtx { .. } => InputKind::Evtx,
            InputSource::Carve(_) => InputKind::Carve,
        }
    }

    /// Takes the reader of an EVTX input, opening it if it is not open.
    fn take_reader(&mut self) -> io::Result<Box<dyn ReadSeek + 'a>> {
        let InputSource::Evtx { reader, open } = &mut self.source else {
            return Err(io::Error::other("a carve has no reader"));
        };
        match (reader.take(), open) {
            (Some(reader), _) => Ok(reader),
            (None, Some(open)) => open(),
            (None, None) => Err(io::Error::other("the input's reader was lost")),
        }
    }

    /// Gives back the reader that [`take_reader`](Self::take_reader) took. An input that can
    /// open it again closes it unless `keep` is set.
    fn put_reader(&mut self, taken: Box<dyn ReadSeek + 'a>, keep: bool) {
        if let InputSource::Evtx { reader, open } = &mut self.source
            && (keep || open.is_none())
        {
            *reader = Some(taken);
        }
    }

    /// Closes the reader of an input that can open it again.
    fn close(&mut self) {
        if let InputSource::Evtx { reader, open } = &mut self.source
            && open.is_some()
        {
            *reader = None;
        }
    }
}

/// A rebuild of the logs in one or more inputs (see the [module docs](self)).
///
/// With no inputs, a rebuild writes no logs, and [`write_to`](Self::write_to) writes only a
/// report that lists none.
///
/// ```no_run
/// use evtx::carve::CarvedEvtx;
/// use evtx::rebuild::{CarveInput, EvtxInput, Rebuild};
/// use std::fs::File;
///
/// // A damaged log and a carve of a disk image, with copies of each other's records.
/// let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
/// let rebuilt = Rebuild::new()
///     .input(EvtxInput::path("Security.evtx"))
///     .input(CarveInput::new("disk.img", &mut carved))
///     .recover_records(true)
///     .write_to_memory()?;
/// for file in &rebuilt.files {
///     eprintln!("{}: {} bytes", file.name, file.bytes.len());
/// }
/// for log in &rebuilt.report.logs {
///     let found = log.found_in();
///     eprintln!("{:?}: {} records found only in the carve", log.log, found.carve_only);
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Rebuild<'a> {
    inputs: Vec<Input<'a>>,
    recover_records: bool,
    validate_checksums: bool,
    threads: usize,
    ansi_codec: AnsiCodec,
    chunk_provenance: bool,
}

impl fmt::Debug for Rebuild<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rebuild")
            .field("inputs", &self.inputs.len())
            .field("recover_records", &self.recover_records)
            .field("validate_checksums", &self.validate_checksums)
            .field("threads", &self.threads)
            .field("ansi_codec", &self.ansi_codec.name())
            .field("chunk_provenance", &self.chunk_provenance)
            .finish()
    }
}

impl Default for Rebuild<'_> {
    fn default() -> Self {
        Rebuild {
            inputs: Vec::new(),
            recover_records: false,
            validate_checksums: false,
            threads: 0,
            ansi_codec: encoding_rs::WINDOWS_1252,
            chunk_provenance: false,
        }
    }
}

impl<'a> Rebuild<'a> {
    /// Creates a rebuild with no inputs. By default it takes no records from chunk slack,
    /// reads chunks whose CRC32s do not match, uses as many threads as there are CPUs, and
    /// decodes ANSI strings as windows-1252.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an input: an [`EvtxInput`] or a [`CarveInput`].
    pub fn input(mut self, input: impl RebuildInput<'a>) -> Self {
        self.inputs.push(sealed::Sealed::into_input(input));
        self
    }

    /// Sets whether to also take the records in the slack of each chunk, past its records, as
    /// the parser does with `ParserSettings::recover_records`.
    pub fn recover_records(mut self, recover_records: bool) -> Self {
        self.recover_records = recover_records;
        self
    }

    /// Sets whether to skip the records of a chunk whose CRC32s do not match, as the parser
    /// does with `ParserSettings::validate_checksums`.
    pub fn validate_checksums(mut self, validate_checksums: bool) -> Self {
        self.validate_checksums = validate_checksums;
        self
    }

    /// Sets the number of threads that parse the inputs: 0 (the default) for as many as there
    /// are CPUs. Without the `multithreading` feature, one thread is used.
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// Sets the code page used to decode ANSI strings. It affects log names and duplicate
    /// detection, because both use the rendered text.
    pub fn ansi_codec(mut self, ansi_codec: AnsiCodec) -> Self {
        self.ansi_codec = ansi_codec;
        self
    }

    /// Sets whether the report lists, for each carve, the records found in each of its chunks
    /// and how many of them no EVTX input has ([`InputReport::chunks`]). Off by default: a
    /// carve of a large disk image has thousands of chunks.
    pub fn chunk_provenance(mut self, chunk_provenance: bool) -> Self {
        self.chunk_provenance = chunk_provenance;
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

    /// Writes the files into `dir`, which is created if it does not exist, and then the
    /// report, [`REPORT_FILE_NAME`]. Returns the report.
    ///
    /// The report's name is reserved before any input is read, so a rebuild into a directory
    /// that already contains a report fails at once unless `dir` allows replacing it.
    ///
    /// # Errors
    ///
    /// Fails if the directory or a file cannot be written, or if an input that was read once
    /// cannot be read again. The error contains the report of the files completed, which is
    /// also written into the directory when that is possible.
    pub fn write_to(self, dir: &OutputDir) -> Result<RebuildReport, RebuildError> {
        let fail = |kind| RebuildError {
            kind,
            report: Box::default(),
        };
        if let Err(source) = std::fs::create_dir_all(&dir.path) {
            return Err(fail(RebuildErrorKind::CreateDir {
                path: dir.path.clone(),
                source,
            }));
        }
        let paths: Vec<&Path> = self
            .inputs
            .iter()
            .filter_map(|i| i.path.as_deref())
            .collect();
        let write_err = |path: PathBuf| move |source| RebuildErrorKind::Write { path, source };
        let mut publisher =
            Publisher::new(dir, &paths).map_err(|err| fail(write_err(dir.path.clone())(err)))?;
        let report_path = dir.path.join(REPORT_FILE_NAME);
        let report_file = publisher
            .begin(REPORT_FILE_NAME)
            .map_err(|err| fail(write_err(report_path.clone())(err)))?;
        let result = self.run(&mut publisher, LIMITS);
        let (report, error) = match &result {
            Ok(report) => (report, None),
            Err(error) => (&*error.report, Some(error)),
        };
        let written = publisher.write_json(report_file, &report.to_json(error));
        match (result, written) {
            (Ok(report), Ok(_)) => Ok(report),
            (Ok(report), Err(source)) => Err(RebuildError {
                kind: RebuildErrorKind::Write {
                    path: report_path,
                    source,
                },
                report: Box::new(report),
            }),
            (Err(error), _) => Err(error),
        }
    }

    /// Writes the files into memory. Returns them with the report.
    ///
    /// # Errors
    ///
    /// Fails if an input that was read once cannot be read again.
    pub fn write_to_memory(self) -> Result<MemoryRebuild, RebuildError> {
        let mut sink = MemorySink::default();
        let report = self.run(&mut sink, LIMITS)?;
        Ok(MemoryRebuild {
            report,
            files: sink.files,
        })
    }

    /// Rebuilds the logs of the inputs into `sink`, within `limits`.
    fn run<S: Sink>(self, sink: &mut S, limits: Limits) -> Result<RebuildReport, RebuildError> {
        let settings = self.parser_settings();
        let chunk_provenance = self.chunk_provenance;
        let mut inputs = self.inputs;
        let mut index = Index::default();
        index.report.inputs = inputs
            .iter()
            .map(|input| InputReport::new(input.label.clone(), input.kind()))
            .collect();
        let written = if inputs.len() > MAX_INPUTS {
            Err(RebuildErrorKind::TooManyInputs)
        } else {
            index_inputs(&mut inputs, settings, &mut index);
            assign_generations(&mut index, &inputs, chunk_provenance);
            write_logs(&mut inputs, &mut index, sink, limits)
        };
        let mut report = index.report;
        fn first_file(log: &RebuiltLog) -> Option<&str> {
            log.files.first().map(|file| file.file_name.as_str())
        }
        report
            .logs
            .sort_by(|a, b| first_file(a).cmp(&first_file(b)));
        match written {
            Ok(()) => Ok(report),
            Err(kind) => {
                // The log being written when the rebuild stopped is listed only if a file of
                // it is complete.
                report
                    .logs
                    .retain(|log| !log.files.is_empty() || log.generations_not_written > 0);
                Err(RebuildError {
                    kind,
                    report: Box::new(report),
                })
            }
        }
    }
}

/// The files of a rebuild into memory, and its report.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MemoryRebuild {
    /// The report, which lists the same files.
    pub report: RebuildReport,
    /// Each file, in the order written.
    pub files: Vec<MemoryFile>,
}

/// A rebuilt file in memory.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct MemoryFile {
    /// The file's name, as in [`RebuiltFile::file_name`].
    pub name: String,
    /// The file's contents.
    pub bytes: Vec<u8>,
}

/// Where rebuilt files go. A file is begun under its name, and is kept only once it is
/// committed: a pending file dropped before that is removed.
trait Sink {
    type Pending: Write + Seek;

    /// Begins a new, empty file to be named `name`, which is one safe file name.
    fn begin(&mut self, name: &str) -> io::Result<Self::Pending>;

    /// Completes `file`: it gets its name.
    fn commit(&mut self, file: Self::Pending) -> io::Result<()>;

    /// Where the file `name` is, for an error about it.
    fn path(&self, name: &str) -> PathBuf {
        PathBuf::from(name)
    }
}

/// A file's identity, without holding it open: on Unix the device and inode, elsewhere an
/// open handle.
#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
struct FileId(u64, u64);

#[cfg(not(unix))]
#[derive(Debug, PartialEq, Eq)]
struct FileId(same_file::Handle);

impl FileId {
    #[cfg(unix)]
    fn of(path: &Path) -> io::Result<FileId> {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path)?;
        Ok(FileId(meta.dev(), meta.ino()))
    }

    #[cfg(not(unix))]
    fn of(path: &Path) -> io::Result<FileId> {
        same_file::Handle::from_path(path).map(FileId)
    }
}

/// Writes files into an [`OutputDir`], never over a protected file.
struct Publisher<'d> {
    dir: &'d OutputDir,
    /// The files that may not be replaced, with a path of each.
    protected: Vec<(FileId, PathBuf)>,
    random: std::hash::RandomState,
    attempt: u64,
}

impl<'d> Publisher<'d> {
    /// A publisher into `dir` that protects its files and `inputs`, which are found now: a
    /// file that does not exist can't be replaced. With [`OnExisting::Fail`] no file is
    /// replaced, so none needs to be found (on Windows, finding one holds it open).
    fn new(dir: &'d OutputDir, inputs: &[&Path]) -> io::Result<Self> {
        let protected = match dir.on_existing {
            OnExisting::Fail => Vec::new(),
            OnExisting::Replace => dir
                .protected
                .iter()
                .map(PathBuf::as_path)
                .chain(inputs.iter().copied())
                .filter_map(|path| Some((FileId::of(path).ok()?, path.to_path_buf())))
                .collect(),
        };
        Ok(Publisher {
            dir,
            protected,
            random: std::hash::RandomState::new(),
            attempt: 0,
        })
    }

    /// Fails if the file at `target` is a protected file.
    fn check_protected(&self, target: &Path) -> io::Result<()> {
        let Ok(id) = FileId::of(target) else {
            return Ok(());
        };
        match self
            .protected
            .iter()
            .find(|(protected, _)| *protected == id)
        {
            Some((_, path)) => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} is {}, which may not be replaced",
                    target.display(),
                    path.display()
                ),
            )),
            None => Ok(()),
        }
    }

    /// Writes `value` as JSON into `file` and commits it. Returns its path.
    fn write_json(&mut self, file: StagedFile, value: &impl Serialize) -> io::Result<PathBuf> {
        let mut writer = BufWriter::new(file);
        serde_json::to_writer_pretty(&mut writer, value)?;
        writer.write_all(b"\n")?;
        let file = writer
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?;
        let path = file.target.clone();
        self.commit(file)?;
        Ok(path)
    }
}

/// A file being written under a temporary name in its directory, whose name is reserved (see
/// [`OutputDir`]). Dropped before it is committed, it is removed, and so is its reservation.
struct StagedFile {
    file: File,
    staging: PathBuf,
    target: PathBuf,
    /// The empty file that reserves the name, if this created it: the file it replaces
    /// otherwise, or `None`.
    reserved: Option<FileId>,
    committed: bool,
}

impl Sink for Publisher<'_> {
    type Pending = StagedFile;

    fn begin(&mut self, name: &str) -> io::Result<StagedFile> {
        // The names come from `FileNames`: this is a second check that one can't leave the
        // directory.
        if !is_safe_file_name(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{name}` is not a safe file name"),
            ));
        }
        let target = self.dir.path.join(name);
        let exists = || {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists already", target.display()),
            )
        };
        // The reservation: a new, empty file, or the one to replace.
        let reserved = match File::options().write(true).create_new(true).open(&target) {
            Ok(file) => {
                drop(file);
                match FileId::of(&target) {
                    Ok(id) => Some(id),
                    Err(err) => {
                        // The file is new and empty: it is no longer reserved.
                        let _ = std::fs::remove_file(&target);
                        return Err(err);
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if self.dir.on_existing == OnExisting::Fail {
                    return Err(exists());
                }
                self.check_protected(&target)?;
                None
            }
            Err(err) => return Err(err),
        };
        let mut staged = None;
        for _ in 0..16 {
            self.attempt += 1;
            let staging = self.dir.path.join(format!(
                "{name}.{:016x}.partial",
                self.random.hash_one(self.attempt)
            ));
            match File::options()
                .write(true)
                .read(true)
                .create_new(true)
                .open(&staging)
            {
                Ok(file) => {
                    staged = Some((file, staging));
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    remove_reservation(&target, reserved.as_ref());
                    return Err(err);
                }
            }
        }
        let Some((file, staging)) = staged else {
            remove_reservation(&target, reserved.as_ref());
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("no free temporary name for {}", target.display()),
            ));
        };
        Ok(StagedFile {
            file,
            staging,
            target,
            reserved,
            committed: false,
        })
    }

    fn commit(&mut self, mut file: StagedFile) -> io::Result<()> {
        file.file.flush()?;
        file.file.sync_all()?;
        // On Windows a `FileId` holds its file open, and a file that is open can't be renamed
        // over: the reservation is let go of before the rename.
        let reserved = file.reserved.take();
        match &reserved {
            // Still the empty file that reserved the name. (A file put in its place can get
            // its inode number: one that is not empty is not ours either.)
            Some(reserved) => {
                if !is_reservation(&file.target, reserved) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!(
                            "{} was replaced while it was written",
                            file.target.display()
                        ),
                    ));
                }
            }
            None => self.check_protected(&file.target)?,
        }
        let had_reservation = reserved.is_some();
        drop(reserved);
        if let Err(err) = std::fs::rename(&file.staging, &file.target) {
            // The reservation was there a moment ago: remove it if it is still an empty file.
            if had_reservation
                && std::fs::symlink_metadata(&file.target)
                    .is_ok_and(|meta| meta.is_file() && meta.len() == 0)
            {
                let _ = std::fs::remove_file(&file.target);
            }
            return Err(err);
        }
        file.committed = true;
        Ok(())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path.join(name)
    }
}

/// Whether `target` is still the empty file `reserved` that reserved its name.
fn is_reservation(target: &Path, reserved: &FileId) -> bool {
    FileId::of(target).ok().as_ref() == Some(reserved)
        && std::fs::symlink_metadata(target).is_ok_and(|meta| meta.is_file() && meta.len() == 0)
}

/// Removes the empty file that reserved `target`, if it is still the one created.
fn remove_reservation(target: &Path, reserved: Option<&FileId>) {
    if let Some(reserved) = reserved
        && is_reservation(target, reserved)
        && let Err(err) = std::fs::remove_file(target)
    {
        log::warn!(
            "rebuild: the empty file {}, which reserved its name, could not be removed: {err}",
            target.display()
        );
    }
}

impl Write for StagedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for StagedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file.seek(pos)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        if let Err(err) = std::fs::remove_file(&self.staging)
            && err.kind() != io::ErrorKind::NotFound
        {
            log::warn!(
                "rebuild: {}, which could not be written whole, is still there: {err}",
                self.staging.display()
            );
        }
        remove_reservation(&self.target, self.reserved.as_ref());
    }
}

/// Keeps the files written in memory.
#[derive(Default)]
struct MemorySink {
    files: Vec<MemoryFile>,
}

impl Sink for MemorySink {
    type Pending = MemoryPending;

    fn begin(&mut self, name: &str) -> io::Result<MemoryPending> {
        Ok(MemoryPending {
            name: name.to_string(),
            data: Cursor::new(Vec::new()),
        })
    }

    fn commit(&mut self, file: MemoryPending) -> io::Result<()> {
        self.files.push(MemoryFile {
            name: file.name,
            bytes: file.data.into_inner(),
        });
        Ok(())
    }
}

/// A file being written into memory.
struct MemoryPending {
    name: String,
    data: Cursor<Vec<u8>>,
}

impl Write for MemoryPending {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.data.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for MemoryPending {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.data.seek(pos)
    }
}

/// [`Entry::flags`]: the record was found in an EVTX input.
const FROM_EVTX: u8 = 1;
/// [`Entry::flags`]: the record was found in a carve.
const FROM_CARVE: u8 = 2;
/// [`Entry::flags`]: the record names a log, but is in the unknown log because it was first
/// seen after [`MAX_LOGS`] others.
const PAST_LOG_LIMIT: u8 = 4;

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
    /// [`FROM_EVTX`], [`FROM_CARVE`] and [`PAST_LOG_LIMIT`]. Once copies are dropped, the
    /// record kept has the kinds of input of all its copies.
    flags: u8,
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

/// A record's rendered XML, hashed with SipHash under a key chosen for each run. Only records
/// of one log with the same ID and timestamp are compared, and those whose hashes are the same
/// are taken for copies of one record, without their XML compared: two that differ hash the
/// same with a chance of about 2^-64, and whoever wrote the source could not know the key to
/// make two hash the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RenderHash(u64);

impl RenderHash {
    fn of(key: &std::hash::RandomState, xml: &[u8]) -> Self {
        let mut hasher = key.build_hasher();
        hasher.write(xml);
        RenderHash(hasher.finish())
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

/// What goes with a chunk of an input through the first read.
struct ChunkTag {
    input: u16,
    /// Where its records were found, unless they are in its slack.
    source: RecordSource,
    /// The lone records that a carve left out of it.
    left_out: Vec<LeftOut>,
}

/// What the first read found in one chunk, on the parser's threads.
struct ChunkIndex {
    tag: ChunkTag,
    number: u64,
    records: Vec<Found>,
    /// The logs that its records name, each once.
    names: Vec<LogName>,
    /// The records lost, and why.
    lost: Vec<(Loss, String)>,
}

/// What the first read learns about an input outside its chunks.
enum InputNote {
    /// It could not be opened, or it is no EVTX file.
    Error(usize, String),
    /// Its file header could not be read.
    DamagedHeader(usize),
    /// A carve was made: the bytes that it could not read, and the lone records that it lost
    /// before any chunk was read.
    Carved(usize, u64, LoneRecordLosses),
    /// The lone records that a carve left out of a chunk with no records to index.
    LeftOut(usize, Vec<LeftOut>),
}

/// The chunks of the inputs, one input after the other, read on the caller's thread for the
/// first read. An input given by its path or a function is opened when its turn comes and
/// closed after.
struct FirstRead<'i, 'a> {
    inputs: &'i mut [Input<'a>],
    notes: Rc<RefCell<Vec<InputNote>>>,
    next_input: usize,
    reading: Option<Reading<'a>>,
    validate_checksums: bool,
}

/// The input being read.
enum Reading<'a> {
    Evtx {
        input: usize,
        parser: EvtxParser<Box<dyn ReadSeek + 'a>>,
        next: u64,
        /// Its file header could not be read.
        damaged: bool,
        /// A chunk was found in it.
        found: bool,
    },
    Carve {
        input: usize,
        next: usize,
        sources: Vec<RecordSource>,
    },
}

impl<'a> FirstRead<'_, 'a> {
    /// Starts reading input `number`, or notes why it can't be read.
    fn start(&mut self, number: usize) -> Option<Reading<'a>> {
        let input = &mut self.inputs[number];
        if let InputSource::Carve(carve) = &mut input.source {
            return match carve.open() {
                Ok(carved) => {
                    self.notes.borrow_mut().push(InputNote::Carved(
                        number,
                        carved.unreadable_bytes(),
                        carved.planning_losses(),
                    ));
                    Some(Reading::Carve {
                        input: number,
                        next: 0,
                        sources: carved.chunk_sources(),
                    })
                }
                Err(err) => {
                    self.notes
                        .borrow_mut()
                        .push(InputNote::Error(number, error_chain(&err)));
                    None
                }
            };
        }
        let settings = ParserSettings::new().validate_checksums(self.validate_checksums);
        let parser = input
            .take_reader()
            .map_err(EvtxError::from)
            .and_then(EvtxParser::from_read_seek_any_header);
        match parser {
            Ok((parser, damaged)) => Some(Reading::Evtx {
                input: number,
                parser: parser.with_configuration(settings),
                next: 0,
                damaged,
                found: false,
            }),
            Err(err) => {
                self.notes
                    .borrow_mut()
                    .push(InputNote::Error(number, error_chain(&err)));
                None
            }
        }
    }
}

impl Iterator for FirstRead<'_, '_> {
    type Item = (EvtxResult<EvtxChunkData>, u64, ChunkTag);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let reading = match &mut self.reading {
                Some(reading) => reading,
                None => {
                    let number = self.next_input;
                    if number == self.inputs.len() {
                        return None;
                    }
                    self.next_input += 1;
                    self.reading = self.start(number);
                    continue;
                }
            };
            match reading {
                Reading::Evtx {
                    input,
                    parser,
                    next,
                    found,
                    ..
                } => {
                    let tag = ChunkTag {
                        input: *input as u16,
                        source: RecordSource::Chunk,
                        left_out: Vec::new(),
                    };
                    if let Some((chunk, number)) = parser.find_next_chunk(*next, u64::MAX) {
                        *next = number.saturating_add(1);
                        *found = true;
                        return Some((chunk, number, tag));
                    }
                }
                Reading::Carve {
                    input,
                    next,
                    sources,
                } => {
                    if let Some(&source) = sources.get(*next) {
                        let number = *next as u64;
                        *next += 1;
                        let InputSource::Carve(carve) = &mut self.inputs[*input].source else {
                            continue;
                        };
                        let Some(carved) = carve.get() else {
                            continue;
                        };
                        let mut tag = ChunkTag {
                            input: *input as u16,
                            source,
                            left_out: Vec::new(),
                        };
                        let chunk = match carved.read_chunk(number as usize) {
                            Ok(read) => {
                                tag.left_out = read.left_out;
                                // A chunk of lone records has the header and CRC32s that the
                                // carve wrote, which say nothing of the evidence.
                                let validate =
                                    self.validate_checksums && source != RecordSource::LoneRecord;
                                chunk_from_bytes(read.bytes, number, validate)
                            }
                            Err(err) => Err(EvtxError::chunk(
                                number,
                                crate::err::ChunkError::FailedToReadChunk(err),
                            )),
                        };
                        match chunk {
                            Ok(None) => {
                                if !tag.left_out.is_empty() {
                                    self.notes
                                        .borrow_mut()
                                        .push(InputNote::LeftOut(*input, tag.left_out));
                                }
                                continue;
                            }
                            Ok(Some(chunk)) => return Some((Ok(chunk), number, tag)),
                            Err(err) => return Some((Err(err), number, tag)),
                        }
                    }
                }
            }
            // The input is done: an input that can be opened again is closed.
            if let Some(Reading::Evtx {
                input,
                parser,
                damaged,
                found,
                ..
            }) = self.reading.take()
            {
                self.inputs[input].put_reader(parser.into_inner(), false);
                if damaged {
                    self.notes.borrow_mut().push(if found {
                        InputNote::DamagedHeader(input)
                    } else {
                        InputNote::Error(
                            input,
                            "its file header can't be read and no chunk follows it: \
                             it is no EVTX file"
                                .to_owned(),
                        )
                    });
                }
            }
        }
    }
}

/// `err` and each error under it, joined with `: `.
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(err) = source {
        text.push_str(": ");
        text.push_str(&err.to_string());
        source = err.source();
    }
    text
}

/// The first read of each input: each record's log, ID, timestamp, hash and place. One
/// pipeline reads all the inputs, so that their chunks are parsed in parallel and share the
/// templates compiled.
fn index_inputs(inputs: &mut [Input<'_>], settings: ParserSettings, index: &mut Index) {
    let notes = Rc::new(RefCell::new(Vec::new()));
    let kinds: Vec<u8> = inputs
        .iter()
        .map(|input| match input.kind() {
            InputKind::Evtx => FROM_EVTX,
            InputKind::Carve => FROM_CARVE,
        })
        .collect();
    let read = FirstRead {
        validate_checksums: settings.validate_checksums,
        inputs,
        notes: Rc::clone(&notes),
        next_input: 0,
        reading: None,
    };
    // One key for every thread and input, so that copies hash the same; another for each run.
    let key = std::hash::RandomState::new();
    let chunks = chunk_pipeline_over(
        Arc::new(settings),
        read,
        |err, tag: ChunkTag| Err((err, tag)),
        move |chunk, tag| Ok(index_chunk(chunk, &key, tag)),
    );
    for chunk in chunks {
        match chunk {
            Ok(chunk) => add_chunk(index, chunk, &kinds),
            Err((err, tag)) => {
                let report = &mut index.report.inputs[usize::from(tag.input)];
                log::warn!("rebuild: {}: a chunk is left out: {err}", report.label);
                report.unreadable_chunks += 1;
                report.lose_left_out(&tag.left_out);
            }
        }
    }
    for note in notes.take() {
        match note {
            InputNote::Error(input, error) => {
                let report = &mut index.report.inputs[input];
                log::warn!(
                    "rebuild: {}: the input can't be read: {error}",
                    report.label
                );
                report.error = Some(error);
            }
            InputNote::DamagedHeader(input) => {
                let report = &mut index.report.inputs[input];
                log::warn!(
                    "rebuild: {}: the file header can't be read; reading the chunks after it",
                    report.label
                );
                report.damaged_file_header = true;
            }
            InputNote::LeftOut(input, left_out) => {
                index.report.inputs[input].lose_left_out(&left_out);
            }
            InputNote::Carved(input, unreadable_bytes, planned) => {
                // What the carve lost before its chunks were read.
                let report = &mut index.report.inputs[input];
                report.unreadable_bytes = unreadable_bytes;
                report.records += planned.total();
                report.losses.lone_records.too_large += planned.too_large;
                report.losses.lone_records.unreadable += planned.unreadable;
                report.losses.lone_records.changed += planned.changed;
                report.losses.lone_records.unparsable += planned.unparsable;
            }
        }
    }
}

/// Adds what the first read found in `chunk` to `index`.
fn add_chunk(index: &mut Index, chunk: ChunkIndex, kinds: &[u8]) {
    let input = chunk.tag.input;
    let report = &mut index.report.inputs[usize::from(input)];
    report.lose_left_out(&chunk.tag.left_out);
    for (loss, why) in &chunk.lost {
        report.records += 1;
        report.lose(*loss, 1, format_args!("chunk {}: {why}", chunk.number));
    }
    report.records += chunk.records.len() as u64;
    let kind = kinds[usize::from(input)];
    let logs: Vec<u32> = chunk
        .names
        .into_iter()
        .map(|name| index.log(Some(name)))
        .collect();
    for found in chunk.records {
        let (log, flags) = match found.name {
            Some(name) => {
                let log = logs[name as usize];
                let past_limit = Some(log) == index.unknown;
                (log, kind | if past_limit { PAST_LOG_LIMIT } else { 0 })
            }
            None => (index.unknown_log(), kind),
        };
        index.entries.push(Entry {
            log,
            generation: None,
            id: found.id,
            filetime: found.filetime,
            hash: found.hash,
            input,
            chunk: chunk.number,
            binxml_offset: found.binxml_offset,
            binxml_len: found.binxml_len,
            source: if found.recovered {
                RecordSource::Slack
            } else {
                chunk.tag.source
            },
            flags,
        });
    }
}

/// Indexes the records of `chunk` that the parser yields, as it prints them: a record carved
/// from the chunk's slack that does not render is noise, and is not counted, and records are
/// looked for again inside it. An error at a lone record that the carve left out of the chunk
/// is that record's: the carve counts it.
fn index_chunk(
    chunk: &mut EvtxChunk<'_>,
    key: &std::hash::RandomState,
    tag: ChunkTag,
) -> ChunkIndex {
    let number = chunk.number.unwrap_or_default();
    let data = chunk.data;
    let mut index = ChunkIndex {
        tag,
        number,
        records: Vec::new(),
        names: Vec::new(),
        lost: Vec::new(),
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
            Err(EvtxError::FailedToReadRecordAt { offset, .. })
                if index
                    .tag
                    .left_out
                    .iter()
                    .any(|left_out| u64::from(left_out.offset) == offset) =>
            {
                continue;
            }
            Err(err) => {
                index
                    .lost
                    .push((Loss::Unreadable, format!("a record can't be read: {err}")));
                continue;
            }
        };
        xml.clear();
        if let Err(err) = record.render_into(false, &mut xml) {
            if record.recovered {
                records.skip_noise(&record);
            } else {
                index.lost.push((
                    Loss::Unreadable,
                    format!("record {} can't be rendered: {err}", record.event_record_id),
                ));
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
            index.lost.push((
                Loss::NotRewritten,
                format!(
                    "record {} is not where a chunk can hold it",
                    record.event_record_id
                ),
            ));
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
fn assign_generations(index: &mut Index, inputs: &[Input<'_>], chunk_provenance: bool) {
    let entries = &mut index.entries;
    let reports = &mut index.report.inputs;
    // Of copies, the one from the most certain place is first, then the one in the first
    // input and chunk, so that the records kept of a log come from as few chunks as they can.
    entries.sort_unstable_by_key(|e| {
        (
            e.log,
            e.id,
            e.filetime,
            e.hash,
            e.source,
            e.input,
            e.chunk,
            e.binxml_offset,
        )
    });
    let copies = |a: &Entry, b: &Entry| {
        (a.log, a.id, a.filetime, a.hash) == (b.log, b.id, b.filetime, b.hash)
    };
    let count_chunks =
        chunk_provenance && inputs.iter().any(|input| input.kind() == InputKind::Carve);
    // When asked: the records of each chunk of each carve, and those of them that no EVTX
    // input has.
    let mut carved: HashMap<(u16, u64), (u64, u64)> = HashMap::new();
    for group in entries.chunk_by_mut(copies) {
        let kinds = group.iter().fold(0, |kinds, e| kinds | e.flags);
        if count_chunks {
            let only_in_carves = u64::from(kinds & FROM_EVTX == 0);
            // Each copy's own kind of input, before the one kept takes all of them.
            for e in group.iter().filter(|e| e.flags & FROM_CARVE != 0) {
                let counts = carved.entry((e.input, e.chunk)).or_default();
                counts.0 += 1;
                counts.1 += only_in_carves;
            }
        }
        group[0].flags |= kinds & (FROM_EVTX | FROM_CARVE);
        for copy in &group[1..] {
            reports[usize::from(copy.input)].duplicates += 1;
        }
    }
    entries.dedup_by(|later, kept| copies(later, kept));
    // The hashes are keyed for each run: records that differ, with the same ID and timestamp,
    // are put back in an order that does not depend on them, so that which of them goes on
    // which generation is the same on every run. A record's place is unique.
    entries.sort_unstable_by_key(|e| {
        (
            e.log,
            e.id,
            e.filetime,
            e.source,
            e.input,
            e.chunk,
            e.binxml_offset,
        )
    });
    let mut carved: Vec<_> = carved.into_iter().collect();
    carved.sort_unstable_by_key(|&(place, _)| place);
    for ((input, chunk), (records, only_in_carves)) in carved {
        reports[usize::from(input)].chunks.push(CarvedChunkRecords {
            chunk,
            records,
            only_in_carves,
        });
    }

    let mut files = 0usize;
    for log in entries.chunk_by_mut(|a, b| a.log == b.log) {
        let mut generations: Vec<Generation> = Vec::new();
        for group in log.chunk_by_mut(|a, b| a.id == b.id) {
            place_group(group, &mut generations, &mut files, reports);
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
    reports: &mut [InputReport],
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
            reports[usize::from(entry.input)].lose(
                Loss::OverFileLimit,
                1,
                format_args!(
                    "record {} is left out: its log has {MAX_GENERATIONS} generations, or all \
                     logs have {MAX_FILES}",
                    entry.id
                ),
            );
        }
    }
}

/// The chunks of the inputs read again, the least recently used replaced first.
#[derive(Default)]
struct ChunkCache {
    slots: Vec<CachedChunk>,
    by_place: HashMap<ChunkPlace, usize>,
    clock: u64,
    /// The inputs open to be read again that can be opened again when they are needed, the
    /// least recently used first.
    open: Vec<usize>,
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
    /// The lone records that a carve left out of it on this read.
    left_out: Vec<LeftOut>,
    used: u64,
}

impl ChunkCache {
    fn get(
        &mut self,
        inputs: &mut [Input<'_>],
        place: ChunkPlace,
    ) -> Result<&CachedChunk, RebuildErrorKind> {
        self.clock += 1;
        if let Some(&at) = self.by_place.get(&place) {
            self.slots[at].used = self.clock;
            return Ok(&self.slots[at]);
        }
        let (data, left_out) = self.read(inputs, place)?;
        let chunk = CachedChunk {
            place,
            data,
            left_out,
            used: self.clock,
        };
        let at = if self.slots.len() < CHUNK_CACHE {
            self.slots.push(chunk);
            self.slots.len() - 1
        } else {
            let at = (0..self.slots.len())
                .min_by_key(|&at| self.slots[at].used)
                .unwrap_or_default();
            self.by_place.remove(&self.slots[at].place);
            self.slots[at] = chunk;
            at
        };
        self.by_place.insert(place, at);
        Ok(&self.slots[at])
    }

    /// Reads the chunk at `place` from its input, which is opened if it is not open.
    fn read(
        &mut self,
        inputs: &mut [Input<'_>],
        place: ChunkPlace,
    ) -> Result<(Vec<u8>, Vec<LeftOut>), RebuildErrorKind> {
        let number = usize::from(place.input);
        let input = &mut inputs[number];
        let read_err = |input: &Input<'_>, source| RebuildErrorKind::Read {
            input: input.label.clone(),
            chunk: place.chunk,
            source,
        };
        if let InputSource::Carve(carve) = &mut input.source {
            let chunk = usize::try_from(place.chunk).unwrap_or(usize::MAX);
            let read = match carve.get() {
                Some(carved) => carved.read_chunk(chunk),
                None => Err(io::Error::other("the carve was not made")),
            };
            return read
                .map(|read| (read.bytes, read.left_out))
                .map_err(|source| read_err(input, source));
        }
        let mut reader = input
            .take_reader()
            .map_err(|source| RebuildErrorKind::Open {
                input: input.label.clone(),
                source,
            })?;
        let data = read_chunk_bytes(&mut reader, place.chunk);
        input.put_reader(reader, true);
        // The least recently used input that can be opened again is closed.
        self.open.retain(|&open| open != number);
        self.open.push(number);
        if self.open.len() > OPEN_INPUTS {
            let oldest = self.open.remove(0);
            inputs[oldest].close();
        }
        data.map(|data| (data, Vec::new()))
            .map_err(|err| read_err(&inputs[number], io::Error::other(err)))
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

/// Returns `true` if the record header before `entry`'s BinXML in `chunk` is still the one
/// that the first read found: the magic, the entry's ID and timestamp, and a size that holds
/// the BinXML. An input that changed between the two reads, or a carve that reads a chunk
/// differently the second time, fails it.
fn record_header_matches(chunk: &[u8], entry: &Entry) -> bool {
    let Some(start) = usize::from(entry.binxml_offset).checked_sub(EVTX_RECORD_HEADER_SIZE) else {
        return false;
    };
    let Some(header) = chunk.get(start..start + EVTX_RECORD_HEADER_SIZE) else {
        return false;
    };
    let size = bytes::read_u32_le(header, 4).unwrap_or(0) as usize;
    header.starts_with(EVTX_RECORD_MAGIC)
        && size >= EVTX_RECORD_HEADER_SIZE + usize::from(entry.binxml_len)
        && bytes::read_u64_le(header, 8) == Some(entry.id)
        && bytes::read_u64_le(header, 16) == Some(entry.filetime)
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
    inputs: &mut [Input<'_>],
    index: &mut Index,
    sink: &mut S,
    limits: Limits,
) -> Result<(), RebuildErrorKind> {
    let mut writer = LogWriter {
        inputs,
        cache: ChunkCache::default(),
        names: FileNames::default(),
        report: &mut index.report,
        limits,
    };
    let entries = std::mem::take(&mut index.entries);
    for log in entries.chunk_by(|a, b| a.log == b.log) {
        let past_log_limit = log
            .iter()
            .filter(|entry| entry.flags & PAST_LOG_LIMIT != 0)
            .count() as u64;
        writer.report.logs.push(RebuiltLog {
            log: index.logs[log[0].log as usize].clone(),
            files: Vec::new(),
            generations_not_written: 0,
            past_log_limit,
        });
        let mut naming = LogNaming {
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
                let written = writer.write_file(sink, &mut naming, &mut part, rest, previous)?;
                rest = &rest[written.taken..];
                previous = written.last;
                part.part = part.part.saturating_add(1);
            }
            if part.generation.is_none()
                && let Some(log) = writer.report.logs.last_mut()
            {
                log::warn!(
                    "rebuild: none of the {} records of a generation of the log {:?} can be \
                     written: it has no file",
                    generation.len(),
                    log.log.as_ref().map(|name| (&name.computer, &name.channel))
                );
                log.generations_not_written += 1;
            }
        }
    }
    Ok(())
}

/// How the files of the log being written are named.
struct LogNaming {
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

/// What [`LogWriter::write_file`] wrote.
struct FileWritten {
    /// How many of the records offered it took: written, or lost.
    taken: usize,
    /// The last record written so far in the generation.
    last: Option<RecordPoint>,
}

/// What the second pass writes with.
struct LogWriter<'w, 'i> {
    inputs: &'w mut [Input<'i>],
    cache: ChunkCache,
    names: FileNames,
    report: &'w mut RebuildReport,
    limits: Limits,
}

/// A file being written: begun with its first chunk, so that a generation none of whose
/// records can be written has no file.
struct OutFile<P> {
    file: Option<P>,
    /// Its name, once it is begun.
    name: String,
    chunks: u64,
    records: u64,
}

impl<P: Write + Seek> OutFile<P> {
    /// Writes the chunk that `chunk` holds, with its records numbered on from the last one's.
    /// `name` names the file when this is its first chunk. A file that fails is dropped, and
    /// so removed.
    fn write<S: Sink<Pending = P>>(
        &mut self,
        sink: &mut S,
        chunk: ChunkWriter,
        name: impl FnOnce() -> String,
    ) -> io::Result<()> {
        let first_number = self.records + 1;
        self.records += chunk.records();
        let chunk = chunk.finish_numbered(first_number);
        let mut file = match self.file.take() {
            Some(file) => file,
            None => {
                self.name = name();
                let mut file = sink.begin(&self.name)?;
                // The file header, once the chunks are known.
                file.write_all(&[0; crate::evtx_parser::EVTX_FILE_HEADER_SIZE])?;
                file
            }
        };
        file.write_all(&chunk)?;
        self.file = Some(file);
        self.chunks += 1;
        Ok(())
    }

    /// Writes the file header and commits the file. Returns whether there is a file.
    fn finish<S: Sink<Pending = P>>(self, sink: &mut S, next_record_id: u64) -> io::Result<bool> {
        let Some(mut file) = self.file else {
            return Ok(false);
        };
        let header = file_header(self.chunks as usize, next_record_id, false);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        sink.commit(file)?;
        Ok(true)
    }
}

/// What a file being written says about its records.
struct FileStats {
    first: Option<RecordPoint>,
    last: Option<RecordPoint>,
    missing: Vec<MissingRange>,
    sources: SourceCounts,
    found_in: FoundIn,
    from_inputs: BTreeMap<u16, u64>,
}

impl FileStats {
    /// The stats of a file whose generation's last record before it is `previous`.
    fn after(previous: Option<RecordPoint>) -> Self {
        FileStats {
            first: None,
            last: previous,
            missing: Vec::new(),
            sources: SourceCounts::default(),
            found_in: FoundIn::default(),
            from_inputs: BTreeMap::new(),
        }
    }

    /// Adds `entry`, the record after the last one added, by ID.
    fn add(&mut self, entry: &Entry) {
        let point = RecordPoint {
            event_record_id: entry.id,
            timestamp: filetime_to_timestamp(entry.filetime).unwrap_or(Timestamp::UNIX_EPOCH),
        };
        if let Some(previous) = self.last
            && entry.id > previous.event_record_id + 1
        {
            self.missing.push(MissingRange {
                previous,
                next: point,
            });
        }
        self.first.get_or_insert(point);
        self.last = Some(point);
        self.sources.add(entry.source);
        self.found_in.add(entry.flags);
        *self.from_inputs.entry(entry.input).or_default() += 1;
    }
}

/// The file being written by [`LogWriter::write_file`], and the chunk being filled.
struct FileInProgress<P> {
    out: OutFile<P>,
    chunk: ChunkWriter,
    context: ChunkContext,
    stats: FileStats,
}

/// The report of the input of `entry`.
fn input_report<'r>(report: &'r mut RebuildReport, entry: &Entry) -> &'r mut InputReport {
    &mut report.inputs[usize::from(entry.input)]
}

/// Where a record is, for a message.
struct RecordAt<'e>(&'e Entry);

impl fmt::Display for RecordAt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "record {} in chunk {}", self.0.id, self.0.chunk)
    }
}

/// What became of a record offered to the file being written.
#[derive(Debug, PartialEq, Eq)]
enum Offered {
    /// It is in the chunk being filled, or lost (and counted).
    Taken,
    /// The file is full: it goes in the next part.
    FileFull,
}

/// The name of the next file of the log that `log` names, whose files `naming` names, of the
/// generation and part that `part` says. The log gets its base and the generation its number
/// here: only a log and a generation with a file have them.
fn next_file_name(
    names: &mut FileNames,
    log: Option<&LogName>,
    naming: &mut LogNaming,
    part: &mut FilePart,
) -> String {
    let base = naming.base.get_or_insert_with(|| names.base(log)).clone();
    let generation = *part.generation.get_or_insert_with(|| {
        naming.generations += 1;
        generation_number(naming.generations as usize - 1)
    });
    names.file(&base, generation, part.part)
}

impl LogWriter<'_, '_> {
    /// Writes `entries` (of one generation, in the order of their IDs) into one file, as many
    /// as fit in it, after the part whose last record was `previous`.
    fn write_file<S: Sink>(
        &mut self,
        sink: &mut S,
        naming: &mut LogNaming,
        part: &mut FilePart,
        entries: &[Entry],
        previous: Option<RecordPoint>,
    ) -> Result<FileWritten, RebuildErrorKind> {
        let mut file = FileInProgress {
            out: OutFile {
                file: None,
                name: String::new(),
                chunks: 0,
                records: 0,
            },
            chunk: ChunkWriter::new(),
            context: ChunkContext::new(self.limits.context),
            stats: FileStats::after(previous),
        };
        let mut taken = entries.len();
        for (at, entry) in entries.iter().enumerate() {
            if self.offer(sink, naming, part, &mut file, entry)? == Offered::FileFull {
                taken = at;
                break;
            }
        }
        if !file.chunk.is_empty() {
            self.flush(sink, naming, part, &mut file)?;
        }
        let last = file.stats.last;
        self.finish_file(sink, part, file)?;
        Ok(FileWritten { taken, last })
    }

    /// Puts `entry` in the chunk being filled, writing the chunk when it is full.
    fn offer<S: Sink>(
        &mut self,
        sink: &mut S,
        naming: &mut LogNaming,
        part: &mut FilePart,
        file: &mut FileInProgress<S::Pending>,
        entry: &Entry,
    ) -> Result<Offered, RebuildErrorKind> {
        let limits = self.limits;
        let report = input_report;
        let at = RecordAt(entry);
        // Again when the chunk is full, or its templates take too much: into the next chunk.
        loop {
            let fresh = file.context.size() == 0;
            let chunk = self.cache.get(self.inputs, ChunkPlace::of(entry))?;
            let start = u32::from(entry.binxml_offset).wrapping_sub(EVTX_RECORD_HEADER_SIZE as u32);
            if let Some(left_out) = chunk.left_out.iter().find(|left| left.offset == start) {
                // The carve left the record out when it read the chunk again.
                report(self.report, entry).lose(Loss::LoneRecord(left_out.loss), 1, "");
                return Ok(Offered::Taken);
            }
            if !record_header_matches(&chunk.data, entry) {
                report(self.report, entry).lose(
                    Loss::NotRewritten,
                    1,
                    format_args!("{at} changed in its input after it was first read"),
                );
                return Ok(Offered::Taken);
            }
            let read = read_record_body(&chunk.data, entry, &mut file.context);
            if file.context.is_over() {
                // What this record and the ones before it read takes too much: the chunk is
                // done, and the record is read again into the next.
                file.context = ChunkContext::new(limits.context);
                if fresh {
                    report(self.report, entry).lose(
                        Loss::NotRewritten,
                        1,
                        format_args!("{at} takes too much to write"),
                    );
                    return Ok(Offered::Taken);
                }
                if !file.chunk.is_empty() && self.flush(sink, naming, part, file)? {
                    return Ok(Offered::FileFull);
                }
                continue;
            }
            let body = match read {
                Ok(body) => body,
                Err(err) => {
                    report(self.report, entry).lose(
                        Loss::NotRewritten,
                        1,
                        format_args!("{at} can't be written again: {err}"),
                    );
                    return Ok(Offered::Taken);
                }
            };
            let record = RecordToWrite {
                event_record_id: entry.id,
                filetime: entry.filetime,
                body: &body,
            };
            match file.chunk.pack(&record, &file.context.templates) {
                Packed::In(_) => {
                    file.stats.add(entry);
                    return Ok(Offered::Taken);
                }
                Packed::TooLarge => {
                    report(self.report, entry).lose(
                        Loss::TooLarge,
                        1,
                        format_args!("{at} does not fit in a chunk with its templates"),
                    );
                    file.context = ChunkContext::new(limits.context);
                    return Ok(Offered::Taken);
                }
                Packed::Full(full) => {
                    file.context = ChunkContext::new(limits.context);
                    if self.write_chunk(sink, naming, part, file, full)? {
                        return Ok(Offered::FileFull);
                    }
                }
            }
        }
    }

    /// Writes the chunk being filled into the file. Returns whether the file is full.
    fn flush<S: Sink>(
        &mut self,
        sink: &mut S,
        naming: &mut LogNaming,
        part: &mut FilePart,
        file: &mut FileInProgress<S::Pending>,
    ) -> Result<bool, RebuildErrorKind> {
        let full = std::mem::replace(&mut file.chunk, ChunkWriter::new());
        self.write_chunk(sink, naming, part, file, full)
    }

    /// Writes `chunk` into the file. Returns whether the file is full.
    fn write_chunk<S: Sink>(
        &mut self,
        sink: &mut S,
        naming: &mut LogNaming,
        part: &mut FilePart,
        file: &mut FileInProgress<S::Pending>,
        chunk: ChunkWriter,
    ) -> Result<bool, RebuildErrorKind> {
        let names = &mut self.names;
        let log = self.report.logs.last().and_then(|log| log.log.as_ref());
        file.out
            .write(sink, chunk, || next_file_name(names, log, naming, part))
            .map_err(|source| RebuildErrorKind::Write {
                path: sink.path(&file.out.name),
                source,
            })?;
        Ok(file.out.chunks == self.limits.chunks)
    }

    /// Writes the file header, commits the file, and adds it to the report.
    fn finish_file<S: Sink>(
        &mut self,
        sink: &mut S,
        part: &FilePart,
        file: FileInProgress<S::Pending>,
    ) -> Result<(), RebuildErrorKind> {
        let FileInProgress { out, stats, .. } = file;
        let (chunks, records, file_name) = (out.chunks, out.records, out.name.clone());
        let next_record_id = stats
            .last
            .map_or(1, |last| last.event_record_id.saturating_add(1));
        let written =
            out.finish(sink, next_record_id)
                .map_err(|source| RebuildErrorKind::Write {
                    path: sink.path(&file_name),
                    source,
                })?;
        // A file that holds nothing is a valid log, but says nothing: none is written.
        let (true, Some(generation), Some(first), Some(last)) =
            (written, part.generation, stats.first, stats.last)
        else {
            return Ok(());
        };
        // Its records are written once it is.
        for (&input, &records) in &stats.from_inputs {
            self.report.inputs[usize::from(input)].written += records;
        }
        let Some(log) = self.report.logs.last_mut() else {
            return Ok(());
        };
        log.files.push(RebuiltFile {
            file_name,
            generation,
            part: part.part,
            records,
            chunks,
            first,
            last,
            missing: stats.missing,
            sources: stats.sources,
            found_in: stats.found_in,
            from_inputs: stats
                .from_inputs
                .into_iter()
                .map(|(input, records)| RecordsFromInput {
                    input: usize::from(input),
                    records,
                })
                .collect(),
        });
        Ok(())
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

    fn input_of(log: &[u8]) -> Input<'_> {
        sealed::Sealed::into_input(EvtxInput::reader("log", Cursor::new(log)))
    }

    #[test]
    fn an_entry_takes_48_bytes() {
        // The index holds one for each record found: 1 GiB for 22 million records.
        assert_eq!(std::mem::size_of::<Entry>(), 48);
    }

    #[test]
    fn a_gap_between_two_parts_of_a_file_is_reported() {
        // The log written in parts of 2 chunks, without the records `gone`.
        let log = security_log();
        let parts = |gone: std::ops::Range<u64>| {
            let mut inputs = vec![input_of(&log)];
            let mut index = Index::default();
            index.report.inputs = vec![InputReport::new("log".into(), InputKind::Evtx)];
            index_inputs(&mut inputs, ParserSettings::new(), &mut index);
            index.entries.retain(|entry| !gone.contains(&entry.id));
            assign_generations(&mut index, &inputs, false);
            let limits = Limits {
                chunks: 2,
                ..LIMITS
            };
            write_logs(&mut inputs, &mut index, &mut MemorySink::default(), limits).unwrap();
            let mut parts: Vec<RebuiltFile> = index
                .report
                .logs
                .into_iter()
                .flat_map(|log| log.files)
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
        dropped: Rc<std::cell::Cell<u32>>,
    }

    struct FailingFile(Rc<std::cell::Cell<u32>>);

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

    impl Drop for FailingFile {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    impl Sink for FailingSink {
        type Pending = FailingFile;

        fn begin(&mut self, _: &str) -> io::Result<FailingFile> {
            self.begun += 1;
            Ok(FailingFile(self.dropped.clone()))
        }

        fn commit(&mut self, _: FailingFile) -> io::Result<()> {
            panic!("a file that failed is not committed")
        }
    }

    #[test]
    fn a_file_whose_first_write_fails_is_dropped_without_a_commit() {
        let log = security_log();
        let mut sink = FailingSink::default();
        let failure = Rebuild::new()
            .input(EvtxInput::reader("log", Cursor::new(&log)))
            .run(&mut sink, LIMITS)
            .unwrap_err();
        assert!(matches!(failure.kind, RebuildErrorKind::Write { .. }));
        assert_eq!(failure.report.files().count(), 0);
        assert_eq!(sink.begun, 1);
        assert_eq!(sink.dropped.get(), 1);
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_staged_file_that_fails_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = Publisher::new(&out, &[]).unwrap();
        let mut file = publisher.begin("a.evtx").unwrap();
        // The name is reserved while the file is written under another.
        assert_eq!(names_in(dir.path()).len(), 2);
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"");
        file.write_all(b"half").unwrap();
        drop(file);
        assert!(names_in(dir.path()).is_empty());
    }

    #[test]
    fn a_staged_file_is_not_begun_over_an_existing_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.evtx"), b"theirs").unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = Publisher::new(&out, &[]).unwrap();
        let err = publisher.begin("a.evtx").err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(names_in(dir.path()), ["a.evtx"]);

        let out = out.on_existing(OnExisting::Replace);
        let mut publisher = Publisher::new(&out, &[]).unwrap();
        let mut file = publisher.begin("a.evtx").unwrap();
        file.write_all(b"new").unwrap();
        // The file replaced is there until the new one is complete.
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"theirs");
        publisher.commit(file).unwrap();
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"new");
        assert_eq!(names_in(dir.path()), ["a.evtx"]);
    }

    #[test]
    fn a_staged_file_does_not_replace_one_that_took_its_reserved_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = Publisher::new(&out, &[]).unwrap();
        let mut file = publisher.begin("a.evtx").unwrap();
        file.write_all(b"new").unwrap();
        // Another file is put in the reserved name's place.
        std::fs::remove_file(dir.path().join("a.evtx")).unwrap();
        std::fs::write(dir.path().join("a.evtx"), b"theirs").unwrap();
        let err = publisher.commit(file).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"theirs");
        // Its staged copy is gone.
        assert_eq!(names_in(dir.path()), ["a.evtx"]);
    }

    #[test]
    fn a_protected_file_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.evtx");
        std::fs::write(&input, b"evidence").unwrap();
        std::fs::hard_link(&input, dir.path().join("a.evtx")).unwrap();
        let out = OutputDir::new(dir.path())
            .on_existing(OnExisting::Replace)
            .protect([&input]);
        let mut publisher = Publisher::new(&out, &[]).unwrap();
        assert!(publisher.begin("a.evtx").is_err());
        let file = publisher.begin("b.evtx").unwrap();
        publisher.commit(file).unwrap();
        // An input given by its path is protected as well.
        let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
        let mut publisher = Publisher::new(&out, &[&input]).unwrap();
        assert!(publisher.begin("a.evtx").is_err());
        assert_eq!(std::fs::read(&input).unwrap(), b"evidence");
        assert_eq!(names_in(dir.path()), ["a.evtx", "b.evtx", "input.evtx"]);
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
