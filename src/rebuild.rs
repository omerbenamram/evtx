//! Rebuilds event logs. The records of EVTX files and carves are deduplicated, sorted into
//! their logs, and written as new, valid EVTX files, with a report of what was written and what
//! was lost.
//!
//! [`Rebuild`] takes one or more inputs: EVTX files, which can be damaged ([`EvtxInput`]), and
//! carves ([`CarveInput`]). It reads every record that the parser yields from them, sorts the
//! records into the logs that they name, drops copies, and writes each log as EVTX files that
//! Event Viewer and other EVTX tools open. The files go into a directory
//! ([`Rebuild::write_to`]) or into memory ([`Rebuild::write_to_memory`]).
//!
//! # Logs, generations and files
//!
//! - A *log* is a channel on a computer: the `Channel` and `Computer` elements of a record's
//!   `System` element, as the parser renders them. A record that does not name both as plain
//!   text goes to the unknown log. So does a record of a log that is first seen after
//!   [`MAX_LOGS`] others ([`RebuiltLog::past_log_limit`] counts those).
//! - A log that was cleared, or archived and started again, reuses its record IDs. The rebuild
//!   infers such *generations* from the records. Within a log, the records are taken in the
//!   order of their IDs. A record goes on the generation that it continues, whose last ID is
//!   the one before its own. If no generation continues to it, the record goes on the
//!   generation whose last timestamp is nearest to its own. Records with the same ID go on
//!   different generations, and a record that no generation takes starts a new one.
//!   Generations whose IDs do not overlap are not told apart: they are one generation, with
//!   the IDs between them missing.
//! - Each generation starts a new file and may span several parts. The first generation, by the timestamp of its first record,
//!   is named `<channel>_<computer>.evtx`. A `/` in the channel becomes `%4`, as Windows names
//!   its logs. Later generations get `_gen2`, `_gen3` and on, and the unknown log is
//!   `unknown-log.evtx`. A generation that needs more than 65,535 chunks goes on in parts:
//!   `_part2` and on. When two logs would get the same name (compared without case), the
//!   second gets `~2` after its channel and computer in all of its file names.
//! - Two records of a log with the same ID and timestamp that render the same are one record,
//!   found twice in one input or in several. Only one copy is written. A copy from an intact
//!   chunk is preferred, then one from a compressed chunk, then one from chunk slack, then a
//!   lone record. Among equals, the copy from the earliest input and chunk is written. If that
//!   copy can't be written (it changed in its input after the first read, or it can't be
//!   encoded again), the next copy in that order is, of up to 8.
//!   [`InputReport::duplicates`] counts the copies dropped, and [`RebuiltFile::found_in`]
//!   counts the written records by the kinds of input that held a copy.
//!
//! # File contents
//!
//! A file contains the records of its generation in the order of their IDs, in as few chunks
//! as they fit in. The event record IDs are kept. The record numbers in each file's chunk
//! headers start at 1. Each record renders as the parser renders it in its input. The chunks
//! and the file header are valid, and their CRC32s match. The BinXML of each record is
//! encoded again, with the names and template definitions that it uses, so its bytes can
//! differ from the input's. Each file header names format version 3.1. A file has as many
//! chunks as it needs, not the size that the log was set to.
//!
//! # Losses
//!
//! Every record that the parser yields from an input is written into a file, dropped as a
//! copy, or counted once in that input's [`Losses`]. A record is lost when it cannot be read
//! or rendered, when it cannot be encoded again without changing how it renders, when it does
//! not fit in a chunk with its templates, or when it is past the limit of files. For a carve,
//! the losses also count the lone records that the carve left out, and
//! [`InputKind::Carve`] counts the source bytes that could not be read. The first read
//! fingerprints each chunk with a hash of its bytes. A chunk that hashes otherwise when it is
//! read again to write its records has changed in its input: its records are lost as not
//! rewritten. If an input cannot be opened, the rebuild records the error
//! ([`InputReport::error`]) and continues with the remaining inputs. A rebuild that stops on
//! an error counts the records whose fate it had not decided as
//! [`InputReport::not_processed`]. [`RebuildReport::is_incomplete`] returns whether anything
//! was lost.
//!
//! [`RebuiltFile::missing`] lists the record IDs that a file does not contain. Each range of
//! missing IDs comes with the records on either side of it. Their timestamps are what the
//! surviving records contain. They do not bound when the missing events were written, because
//! a clock can be set back.
//!
//! # Writing to a directory
//!
//! [`Rebuild::write_to`] writes each file under a temporary name in the same directory,
//! `<name>.<random>.partial`, and puts it in place under its name once it is complete (see
//! [`OutputDir`]). It writes a report, [`REPORT_FILE_NAME`], whether the rebuild succeeds or
//! fails. After a failure, the report contains the error and lists only the files that are
//! complete.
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
//!     .carve(CarveInput::new("disk.img", &mut carved))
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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufWriter, Cursor, Read, Seek, SeekFrom, Write};
use std::num::NonZeroU32;
use std::ops::{BitOr, BitOrAssign, RangeInclusive};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Serialize, Serializer};

use crate::binxml::compiled::ChunkBudget;
use crate::binxml::ir::{RecordContent, ValidatedValue};
use crate::binxml::value_variant::BinXmlValue;
use crate::carve::{
    CarveOptions, CarvedEvtx, ChunkOrigin, ChunkRead, JoinedBy, LeftOutRecords, LoneLoss,
    LoneRecordLosses, NtfsCompression,
};
use crate::err::{ChunkError, EvtxError, Result as EvtxResult};
use crate::evtx_chunk::EvtxChunkData;
use crate::evtx_parser::{
    EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE, ReadSeek, chunk_pipeline_over, find_next_chunk,
    read_chunk_bytes,
};
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC, EvtxRecord, record_header};
use crate::model::ir::{Element, IrTree, Node};
use crate::mta::{Source, source, text};
use crate::rewrite::{
    ChunkWriter, Fail, Names, Packed, RecordToWrite, Request, Space, TemplateIndex, TemplateSet,
    Templates, Tok, file_header, read_chunk_template, read_stream,
};
use crate::utils::windows::filetime_to_timestamp;
use crate::{AnsiCodec, EvtxChunk, EvtxFileHeader, ParserSettings, Timestamp};

/// The name of the files of the records whose log is not known.
const UNKNOWN_LOG: &str = "unknown-log";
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
/// What the templates and names read for the chunks being written may take, in bytes. One
/// chunk's records need far less: this bounds what records that could not be written leave
/// behind.
const MAX_CHUNK_CONTEXT: usize = 16 << 20;
/// A `Computer` or `Channel` longer than this, in characters, is not a name that Windows
/// writes: the record's log is taken to be unknown.
const MAX_NAME_LEN: usize = 1024;
/// How long a part of a file name may be, in bytes: file systems take 255.
const MAX_COMPUTER_PART: usize = 64;
const MAX_CHANNEL_PART: usize = 128;

/// How many logs a rebuild tells apart. The records of a log that is first seen after this
/// many others go to the unknown log, and [`RebuiltLog::past_log_limit`] counts them.
pub const MAX_LOGS: usize = 4096;

/// The name of the report that [`Rebuild::write_to`] writes into its directory.
pub const REPORT_FILE_NAME: &str = "rebuild-report.json";

/// Where a record that went into a rebuilt file was found. Of the copies of one record, the
/// one found in the first of these is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum RecordSource {
    Chunk,
    CompressedChunk,
    Slack,
    LoneRecord,
}

/// The number of records of a file, by where they were found.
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

/// The kinds of input that held a copy of a record, and whether the record is in the unknown
/// log only because of [`MAX_LOGS`]. One byte, so that an [`Entry`] stays small.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Flags(u8);

impl Flags {
    /// A copy was found in an EVTX input.
    const EVTX: Flags = Flags(1);
    /// A copy was found in a carve.
    const CARVE: Flags = Flags(2);
    /// The record names a log, but is in the unknown log because its log was first seen after
    /// [`MAX_LOGS`] others.
    const PAST_LOG_LIMIT: Flags = Flags(4);

    fn contains(self, other: Flags) -> bool {
        self.0 & other.0 == other.0
    }

    /// The kinds of input alone.
    fn kinds(self) -> Flags {
        Flags(self.0 & (Flags::EVTX.0 | Flags::CARVE.0))
    }
}

impl BitOr for Flags {
    type Output = Flags;

    fn bitor(self, other: Flags) -> Flags {
        Flags(self.0 | other.0)
    }
}

impl BitOrAssign for Flags {
    fn bitor_assign(&mut self, other: Flags) {
        self.0 |= other.0;
    }
}

/// The number of written records, by the kinds of input that held a copy of each.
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
    fn add(&mut self, flags: Flags) {
        match (flags.contains(Flags::EVTX), flags.contains(Flags::CARVE)) {
            (true, false) => self.evtx_only += 1,
            (false, true) => self.carve_only += 1,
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
/// contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct MissingRange {
    /// The first missing ID.
    pub first_id: u64,
    /// The last missing ID.
    pub last_id: u64,
    /// The number of missing IDs.
    pub count: u64,
    /// The record with the ID before the range. In a part of a file after the first, the range
    /// before its first record follows the last record of the previous part.
    pub previous: RecordPoint,
    /// The record with the ID after the range.
    pub next: RecordPoint,
}

impl MissingRange {
    /// The range between `previous` and `next`, whose IDs are more than one apart.
    fn between(previous: RecordPoint, next: RecordPoint) -> Self {
        MissingRange {
            first_id: previous.event_record_id + 1,
            last_id: next.event_record_id - 1,
            count: next.event_record_id - previous.event_record_id - 1,
            previous,
            next,
        }
    }

    /// Returns the missing IDs.
    pub fn ids(&self) -> RangeInclusive<u64> {
        self.first_id..=self.last_id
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
    /// The generation of its log that it contains. Generations are numbered from 1 in the
    /// order of the timestamps of their first records. Only generations with files are
    /// numbered.
    pub generation: NonZeroU32,
    /// The part of its generation that it contains. A generation of more than 65,535 chunks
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
    /// The ranges of record IDs missing between its first record and its last. In a part after
    /// the first, this also lists the range between the last record of the previous part and
    /// its first. For the unknown log, whose records can come from many logs, these ranges
    /// mean little.
    pub missing: Vec<MissingRange>,
    /// The number of its records, by where they were found.
    pub sources: SourceCounts,
    /// The number of its records, by the kinds of input that held a copy of each.
    pub found_in: FoundIn,
    /// The number of its records written from each input. Only the inputs that it has records
    /// from are listed, in the order of the inputs.
    pub from_inputs: Vec<RecordsFromInput>,
}

impl RebuiltFile {
    /// Returns the number of record IDs missing from the file, in all ranges.
    pub fn missing_records(&self) -> u64 {
        self.missing.iter().map(|range| range.count).sum()
    }
}

/// A log and the files written for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct RebuiltLog {
    /// The log, or `None` for the unknown log.
    pub name: Option<LogName>,
    /// The number of generations that have files.
    pub generations: u32,
    /// The files written, in the order of their generations and parts.
    pub files: Vec<RebuiltFile>,
    /// Generations that produced no file because none of their records could be written. They
    /// are not numbered. Their records are counted in the losses of their inputs.
    pub generations_not_written: u64,
    /// For the unknown log: the number of its records that name a log, but a log that was
    /// first seen after [`MAX_LOGS`] others. Zero for any other log.
    pub past_log_limit: u64,
}

impl RebuiltLog {
    /// Returns the number of records written, by the kinds of input that held a copy of each.
    pub fn found_in(&self) -> FoundIn {
        let mut found_in = FoundIn::default();
        for file in &self.files {
            found_in.add_all(file.found_in);
        }
        found_in
    }
}

/// The kind of an input, and what is known only of that kind. In the JSON, its fields are
/// fields of the [`InputReport`], and `kind` names the kind: `"evtx"` or `"carve"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InputKind {
    /// An EVTX file ([`EvtxInput`]).
    #[non_exhaustive]
    Evtx {
        /// Whether the file header could not be read. The chunks of an EVTX file are at fixed
        /// offsets after its header, so they were read anyway. The header contains no
        /// records.
        damaged_file_header: bool,
    },
    /// A carve ([`CarveInput`]).
    #[non_exhaustive]
    Carve {
        /// The number of source bytes that could not be read
        /// ([`CarvedEvtx::unreadable_bytes`](crate::carve::CarvedEvtx::unreadable_bytes)).
        unreadable_bytes: u64,
        /// The number of records found in each chunk of the carve's virtual file that holds
        /// any, in the order of the chunks. It is listed only when the rebuild was asked for it
        /// ([`Rebuild::chunk_provenance`]). Otherwise it is empty, and the JSON leaves it out.
        #[serde(skip_serializing_if = "Vec::is_empty")]
        chunk_provenance: Vec<CarvedChunkRecords>,
    },
}

/// The number of records that an input contained but that no file contains, by reason. Each
/// record is counted once.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct Losses {
    /// Records that the parser could not read or render. A run of records that it could not
    /// read counts once.
    pub unreadable: u64,
    /// Records that could not be encoded again without changing how they render. A name, a
    /// template definition or a BinXML value that they use could not be read to be written
    /// again, or the input changed between the rebuild's two reads of it.
    pub not_rewritten: u64,
    /// Records too large for a chunk with their templates and names.
    pub too_large: u64,
    /// Records that were not written because their log had 128 generations already, or all
    /// logs had 16,384 between them.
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

/// What became of records of an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Written,
    Duplicate,
    Lost(Loss),
}

/// The number of records found in one chunk of a carve's virtual file, and where the chunk
/// came from in the carve's source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct CarvedChunkRecords {
    /// The chunk's number in the virtual file: see
    /// [`CarvedEvtx::chunk_origin`](crate::carve::CarvedEvtx::chunk_origin).
    pub chunk: u64,
    /// Where the chunk came from in the source.
    pub source: ChunkSource,
    /// The number of records that the parser found in the chunk. This includes the records
    /// dropped as copies and the records lost when the files were written.
    pub records: u64,
    /// The number of those records of which no EVTX input held a copy.
    pub carve_only: u64,
}

/// Where a chunk of a carve's virtual file came from in the carve's source: what
/// [`CarvedEvtx::chunk_origin`](crate::carve::CarvedEvtx::chunk_origin) says, kept after the
/// carve is gone. In the JSON, `kind` names the variant: `"carved"` or `"lone_records"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChunkSource {
    /// A chunk carved from the source (see [`CarvedChunk`](crate::carve::CarvedChunk)).
    #[non_exhaustive]
    Carved {
        /// The source offset of the chunk's magic, or of the LZNT1 sub-block that contains it
        /// for a compressed chunk.
        offset: u64,
        /// The source ranges that contain the chunk's bytes, in order.
        extents: Vec<std::ops::Range<u64>>,
        /// How the chunk was compressed, or `None` for a chunk stored uncompressed.
        compression: Option<NtfsCompression>,
        /// For a chunk reassembled from more than one piece, what proves the join.
        joined_by: Option<JoinedBy>,
    },
    /// A chunk that the carve wrote to hold lone records.
    #[non_exhaustive]
    LoneRecords {
        /// The source offset of each lone record that the carve put in the chunk, in order.
        record_offsets: Vec<u64>,
    },
}

/// What a rebuild read from one input, and what it lost there.
///
/// Its counts balance: `records == written + duplicates + losses.total() + not_processed`.
/// `not_processed` is zero unless the rebuild stopped ([`RebuildError::report`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct InputReport {
    /// The label given to the input. For an input given by its path, this is the path.
    pub label: String,
    /// The kind of input, with what is known only of that kind.
    #[serde(flatten)]
    pub kind: InputKind,
    /// Why the input could not be read at all, or `None`.
    pub error: Option<String>,
    /// The number of records found in the input: the records that the parser yielded from its
    /// chunks, and the lone records that a carve left out.
    pub records: u64,
    /// The number of its records written into a file.
    pub written: u64,
    /// The number of its records dropped as copies of a record of this or another input.
    pub duplicates: u64,
    /// Its records that no file contains, by reason.
    pub losses: Losses,
    /// The number of its records that were found but neither written, dropped as copies nor
    /// lost when the rebuild stopped. Zero for a rebuild that finished.
    pub not_processed: u64,
    /// The number of chunks that the parser could not read. Their records are lost, and are
    /// not counted in `records`.
    pub unreadable_chunks: u64,
}

impl InputReport {
    fn new(label: String, kind: InputKind) -> Self {
        InputReport {
            label,
            kind,
            error: None,
            records: 0,
            written: 0,
            duplicates: 0,
            losses: Losses::default(),
            not_processed: 0,
            unreadable_chunks: 0,
        }
    }

    /// For a carve: the number of source bytes that could not be read. Zero for an EVTX file.
    fn unreadable_bytes(&self) -> u64 {
        match self.kind {
            InputKind::Carve {
                unreadable_bytes, ..
            } => unreadable_bytes,
            InputKind::Evtx { .. } => 0,
        }
    }

    /// Returns `true` if the input contained something that no file contains.
    pub fn is_incomplete(&self) -> bool {
        self.error.is_some()
            || self.not_processed > 0
            || self.losses.total() > 0
            || self.unreadable_chunks > 0
            || self.unreadable_bytes() > 0
    }

    /// Counts `n` records found in the input, whose fate is not decided yet. They are counted
    /// again by [`count`](Self::count) once it is.
    fn found(&mut self, n: u64) {
        self.records += n;
        self.not_processed += n;
    }

    /// Counts `n` records found already ([`found`](Self::found)) whose fate is `fate`. Every
    /// count of records goes through these two, so that the counts balance.
    fn count(&mut self, fate: Fate, n: u64) {
        debug_assert!(self.not_processed >= n, "{n} records counted twice");
        self.not_processed = self.not_processed.saturating_sub(n);
        match fate {
            Fate::Written => self.written += n,
            Fate::Duplicate => self.duplicates += n,
            Fate::Lost(loss) => {
                let losses = &mut self.losses;
                match loss {
                    Loss::Unreadable => losses.unreadable += n,
                    Loss::NotRewritten => losses.not_rewritten += n,
                    Loss::TooLarge => losses.too_large += n,
                    Loss::OverFileLimit => losses.over_file_limit += n,
                    Loss::LoneRecord(loss) => losses.lone_records.add(loss, n),
                }
            }
        }
    }

    /// Counts one record found already lost for `loss`, and logs `why` if it is given. A
    /// carve logs the lone records that it leaves out itself.
    fn lose(&mut self, loss: Loss, why: Option<fmt::Arguments<'_>>) {
        self.count(Fate::Lost(loss), 1);
        if let Some(why) = why {
            log::warn!("rebuild: {}: {why}", self.label);
        }
    }

    /// Takes back one record counted as a copy dropped, whose fate is decided again.
    fn uncount_duplicate(&mut self) {
        debug_assert!(self.duplicates > 0);
        self.duplicates = self.duplicates.saturating_sub(1);
        self.not_processed += 1;
    }

    /// Counts one record found and lost at once, as [`lose`](Self::lose) does.
    fn lose_found(&mut self, loss: Loss, why: Option<fmt::Arguments<'_>>) {
        self.found(1);
        self.lose(loss, why);
    }

    /// Counts the lone records that a carve left out of a chunk: found, and lost.
    fn lose_left_out(&mut self, left_out: &LeftOutRecords) {
        for loss in left_out.losses() {
            self.lose_found(Loss::LoneRecord(loss), None);
        }
    }
}

/// What a rebuild wrote, and what it lost.
///
/// It serializes with three computed fields after its own: `records_lost`, `incomplete`, and,
/// in the report that [`Rebuild::write_to`] writes after a failure, `error`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RebuildReport {
    /// The logs, in the order of the names of their first files.
    pub logs: Vec<RebuiltLog>,
    /// Each input, in the order given.
    pub inputs: Vec<InputReport>,
}

impl RebuildReport {
    /// Returns an iterator over the files written, log by log.
    pub fn files(&self) -> impl Iterator<Item = &RebuiltFile> {
        self.logs.iter().flat_map(|log| &log.files)
    }

    /// Returns the number of records that the inputs contained but that no file contains. Each
    /// record is counted once.
    pub fn records_lost(&self) -> u64 {
        self.inputs.iter().map(|input| input.losses.total()).sum()
    }

    /// Returns the number of copies of records that were dropped.
    pub fn duplicates(&self) -> u64 {
        self.inputs.iter().map(|input| input.duplicates).sum()
    }

    /// Returns the number of chunks of all inputs that the parser could not read.
    pub fn unreadable_chunks(&self) -> u64 {
        self.inputs
            .iter()
            .map(|input| input.unreadable_chunks)
            .sum()
    }

    /// Returns the number of source bytes of all carves that could not be read.
    pub fn unreadable_bytes(&self) -> u64 {
        self.inputs.iter().map(InputReport::unreadable_bytes).sum()
    }

    /// Returns the number of inputs that could not be read at all ([`InputReport::error`]).
    pub fn inputs_not_read(&self) -> usize {
        self.inputs
            .iter()
            .filter(|input| input.error.is_some())
            .count()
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
            records_lost: self.records_lost(),
            incomplete: self.is_incomplete() || error.is_some(),
            error: error.map(|error| error_chain(&error.kind)),
        }
    }
}

/// [`RebuildReport`] as it serializes. The report does not derive `Serialize`, because the
/// JSON also has fields that are computed (`records_lost`, `incomplete`), and the error that
/// stopped the rebuild, which is not part of the report.
#[derive(Serialize)]
struct ReportJson<'a> {
    logs: &'a [RebuiltLog],
    inputs: &'a [InputReport],
    records_lost: u64,
    incomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Serialize for RebuildReport {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.to_json(None).serialize(serializer)
    }
}

/// A rebuild that stopped, with the report of what it had done.
#[derive(Debug, thiserror::Error)]
#[error("the rebuild stopped after it wrote {} files", report.files().count())]
#[non_exhaustive]
pub struct RebuildError {
    /// Why the rebuild stopped.
    #[source]
    pub kind: RebuildErrorKind,
    /// What the rebuild had done when it stopped. Its logs list only the files that are
    /// complete.
    pub report: Box<RebuildReport>,
    /// For [`Rebuild::write_to_memory`]: the files that are complete, in the order written.
    /// Empty for [`Rebuild::write_to`], whose complete files are in the directory.
    pub files: Vec<MemoryFile>,
}

/// Why a rebuild stopped.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RebuildErrorKind {
    /// An input that was read once could not be opened again to write its records.
    #[error("failed to open the input `{input}` again")]
    OpenInput {
        /// The input's label.
        input: String,
        #[source]
        source: io::Error,
    },
    /// A chunk that the first read of an input yielded could not be read again to write its
    /// records.
    #[error("failed to read chunk {chunk} of the input `{input}` again")]
    ReadInput {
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
    /// It could not be told whether a file that may not be replaced exists, so whether a file
    /// written would replace it: the input's own file, or a file that
    /// [`OutputDir::protect`] names. Only with [`OnExisting::Replace`].
    #[error("failed to find {}, which may not be replaced", path.display())]
    Protect {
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
/// Each file is written under a temporary name in the directory, `<name>.<random>.partial`,
/// and put in place under its name once it is complete. A file that fails before then is
/// removed. If the process is killed mid-write, the `.partial` file remains, and the name holds
/// the old file or nothing, never a partly written log.
///
/// - With [`OnExisting::Fail`], a file is put in place by a hard link to its temporary name,
///   which fails if the name is taken, in one step: a file that another process puts there
///   while the rebuild runs is never replaced. Then the temporary name is removed. On a file
///   system without hard links, such as FAT or exFAT, the file is copied into a new file that
///   is created only if the name is free, which is also one step. There, a process killed
///   during the copy can leave a partly written file under the name.
/// - With [`OnExisting::Replace`], the file is renamed over the name, which replaces a file
///   there in one step on Unix and Windows. A protected file ([`OutputDir::protect`]) is not
///   replaced.
///
/// Under either policy, a file is never put in place of a file that the same rebuild wrote. A
/// file system that takes two names to be one (with or without case, or in another Unicode
/// normalization) can make two of a rebuild's names one file: the second file then gets `~2`
/// (and on) in its name.
#[derive(Debug, Clone)]
pub struct OutputDir {
    path: PathBuf,
    on_existing: OnExisting,
    protected: Vec<PathBuf>,
}

impl OutputDir {
    /// Creates a description of the directory at `path`. The directory is created when the
    /// first file is written if it does not exist. Existing files are not replaced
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
    /// spelling), such as a file that a carve given by a closure reads. The files of inputs
    /// created with [`EvtxInput::from_path`] and [`CarveInput::from_path`] are protected
    /// without this.
    pub fn protect<P: Into<PathBuf>>(mut self, paths: impl IntoIterator<Item = P>) -> Self {
        self.protected.extend(paths.into_iter().map(Into::into));
        self
    }

    /// Returns the directory's path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// An EVTX file used as a rebuild input: a path, an open reader, or a closure that opens it.
///
/// An input created from a path or a closure is opened when the rebuild reads it, and closed
/// after. While the files are written, at most 64 such inputs are open at once, so a rebuild of
/// thousands of inputs does not hold thousands of files open.
///
/// The file can be damaged. If its file header cannot be read, its chunks are read anyway at
/// their fixed offsets after the header, and [`InputKind::Evtx`] says so.
pub struct EvtxInput<'a> {
    label: String,
    /// The file to protect, for an input created from a path.
    path: Option<PathBuf>,
    opener: Opener<'a>,
    /// The reader, while it is open.
    opened: Option<Box<dyn ReadSeek + 'a>>,
}

impl fmt::Debug for EvtxInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EvtxInput")
            .field("label", &self.label)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// A closure that opens an EVTX input.
type OpenFn<'a> = Box<dyn FnMut() -> io::Result<Box<dyn ReadSeek + 'a>> + 'a>;

/// How an EVTX input is read.
enum Opener<'a> {
    /// The reader stays open until the rebuild ends.
    Kept,
    /// The reader is opened when it is needed, and can be closed.
    Open(OpenFn<'a>),
}

impl<'a> EvtxInput<'a> {
    /// Creates an input that reads the file at `path`, labelled with the path. The rebuild
    /// never replaces the file (see [`OutputDir::protect`]).
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let open = path.clone();
        EvtxInput {
            label: path.display().to_string(),
            path: Some(path),
            opener: Opener::Open(Box::new(move || {
                let file: Box<dyn ReadSeek> = Box::new(File::open(&open)?);
                Ok(file)
            })),
            opened: None,
        }
    }

    /// Creates an input that reads `reader`. The reader stays open until the rebuild ends.
    pub fn from_reader<R: Read + Seek + 'a>(label: impl Into<String>, reader: R) -> Self {
        EvtxInput {
            label: label.into(),
            path: None,
            opener: Opener::Kept,
            opened: Some(Box::new(reader)),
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
    ///     rebuild = rebuild.evtx(EvtxInput::open_with(format!("file {id}"), move || {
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
            path: None,
            opener: Opener::Open(Box::new(move || {
                let reader: Box<dyn ReadSeek + 'a> = Box::new(open()?);
                Ok(reader)
            })),
            opened: None,
        }
    }

    /// The reader, opened if it is not open.
    fn reader(&mut self) -> io::Result<&mut (dyn ReadSeek + 'a)> {
        if self.opened.is_none()
            && let Opener::Open(open) = &mut self.opener
        {
            self.opened = Some(open()?);
        }
        self.opened
            .as_deref_mut()
            .ok_or_else(|| io::Error::other("the input can't be opened again"))
    }

    /// Closes the reader, if it can be opened again.
    fn close(&mut self) {
        if let Opener::Open(_) = self.opener {
            self.opened = None;
        }
    }
}

/// A carve used as a rebuild input: an existing [`CarvedEvtx`], a source file to carve, or a
/// closure that creates a carve. The rebuild counts its records where the carve found them, and
/// its input report includes what the carve lost.
pub struct CarveInput<'a> {
    label: String,
    /// The source to protect, for an input created from a path.
    path: Option<PathBuf>,
    carve: CarveSlot<'a>,
}

impl fmt::Debug for CarveInput<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CarveInput")
            .field("label", &self.label)
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// A closure that creates a carve.
type CarveFn<'a> = Box<dyn FnOnce() -> io::Result<Box<dyn Carve + 'a>> + 'a>;

mod sealed {
    /// A carve that a [`CarveInput`](super::CarveInput) can read: a
    /// [`CarvedEvtx`](crate::carve::CarvedEvtx), owned or lent mutably. This trait is sealed.
    pub trait IntoCarve<'a> {
        #[doc(hidden)]
        fn into_carve(self) -> BoxedCarve<'a>;
    }

    /// A carve, boxed.
    #[doc(hidden)]
    pub struct BoxedCarve<'a>(pub(super) Box<dyn super::Carve + 'a>);
}

pub use sealed::IntoCarve;

impl<'a, R: Read + Seek + 'a> IntoCarve<'a> for CarvedEvtx<R> {
    fn into_carve(self) -> sealed::BoxedCarve<'a> {
        sealed::BoxedCarve(Box::new(self))
    }
}

impl<'a, R: Read + Seek + 'a> IntoCarve<'a> for &'a mut CarvedEvtx<R> {
    fn into_carve(self) -> sealed::BoxedCarve<'a> {
        sealed::BoxedCarve(Box::new(self))
    }
}

impl<'a> CarveInput<'a> {
    /// Creates an input that reads the chunks and lone records of `carved`. Lend the carve
    /// (`&mut carved`) to look at it after the rebuild, or give it to the input to keep until
    /// the rebuild ends.
    pub fn new(label: impl Into<String>, carved: impl IntoCarve<'a>) -> Self {
        CarveInput {
            label: label.into(),
            path: None,
            carve: CarveSlot::Open(carved.into_carve().0),
        }
    }

    /// Creates an input that carves the file at `path` with `options` when the rebuild first
    /// reads it, labelled with the path. The rebuild never replaces the file (see
    /// [`OutputDir::protect`]). If the file can't be opened or carved, the input is reported as
    /// one that could not be read ([`InputReport::error`]), and the rebuild goes on with the
    /// other inputs.
    ///
    /// ```no_run
    /// use evtx::carve::CarveOptions;
    /// use evtx::rebuild::{CarveInput, OutputDir, Rebuild};
    ///
    /// let report = Rebuild::new()
    ///     .carve(CarveInput::from_path("disk.img", CarveOptions::new()))
    ///     .write_to(&OutputDir::new("rebuilt"))?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_path(path: impl Into<PathBuf>, options: CarveOptions) -> Self {
        Self::from_path_inspected(path, options, |_| {})
    }

    /// Creates an input as [`from_path`](Self::from_path) does, which calls `inspect` with the
    /// carve once it is made, before the rebuild reads it: for example, to say what was found.
    pub fn from_path_inspected<F>(
        path: impl Into<PathBuf>,
        options: CarveOptions,
        inspect: F,
    ) -> Self
    where
        F: FnOnce(&CarvedEvtx<File>) + 'a,
    {
        let path = path.into();
        let open = path.clone();
        let mut input = Self::from_fn(path.display().to_string(), move || {
            let carved = CarvedEvtx::with_options(File::open(&open)?, options)?;
            inspect(&carved);
            Ok(carved)
        });
        input.path = Some(path);
        input
    }

    /// Creates an input whose carve `carve` creates when the rebuild first reads it. The
    /// rebuild keeps the carve until it ends. If `carve` fails, the input is reported as one
    /// that could not be read ([`InputReport::error`]), and the rebuild goes on with the other
    /// inputs. The source is not protected unless [`OutputDir::protect`] names it: use
    /// [`from_path`](Self::from_path) to carve a file.
    ///
    /// ```no_run
    /// use evtx::carve::CarvedEvtx;
    /// use evtx::rebuild::{CarveInput, OutputDir, Rebuild};
    /// use std::io::Cursor;
    ///
    /// // For example, a volume read from a disk image.
    /// fn read_volume() -> std::io::Result<Cursor<Vec<u8>>> {
    ///     # unimplemented!()
    /// }
    /// let report = Rebuild::new()
    ///     .carve(CarveInput::from_fn("volume 2", || CarvedEvtx::new(read_volume()?)))
    ///     .write_to(&OutputDir::new("rebuilt"))?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn from_fn<F, R>(label: impl Into<String>, carve: F) -> Self
    where
        F: FnOnce() -> io::Result<CarvedEvtx<R>> + 'a,
        R: Read + Seek + 'a,
    {
        CarveInput {
            label: label.into(),
            path: None,
            carve: CarveSlot::Pending(Box::new(move || Ok(carve()?.into_carve().0))),
        }
    }

    /// The carve, created now if it is not created yet.
    fn open(&mut self) -> io::Result<&mut (dyn Carve + 'a)> {
        self.carve = match std::mem::replace(&mut self.carve, CarveSlot::Failed) {
            CarveSlot::Pending(create) => CarveSlot::Open(create()?),
            carve => carve,
        };
        self.carve()
            .ok_or_else(|| io::Error::other("the carve could not be created"))
    }

    /// The carve, if it is created.
    fn carve(&mut self) -> Option<&mut (dyn Carve + 'a)> {
        match &mut self.carve {
            CarveSlot::Open(carve) => Some(&mut **carve),
            CarveSlot::Pending(_) | CarveSlot::Failed => None,
        }
    }
}

/// The carve of a [`CarveInput`].
enum CarveSlot<'a> {
    /// Not created yet.
    Pending(CarveFn<'a>),
    Open(Box<dyn Carve + 'a>),
    /// Its closure failed.
    Failed,
}

/// What the rebuild needs of a carve.
trait Carve {
    fn read_chunk(&mut self, index: usize) -> EvtxResult<ChunkRead>;
    /// Where the records of each chunk were found, unless they are in its slack.
    fn chunk_sources(&self) -> Vec<RecordSource>;
    /// Where each chunk came from in the source.
    fn chunk_locations(&self) -> Vec<ChunkSource>;
    fn unreadable_bytes(&self) -> u64;
    /// The lone records left out before any chunk was read.
    fn planning_losses(&self) -> LoneRecordLosses;
}

impl<R: Read + Seek> Carve for CarvedEvtx<R> {
    fn read_chunk(&mut self, index: usize) -> EvtxResult<ChunkRead> {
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

    fn chunk_locations(&self) -> Vec<ChunkSource> {
        // The chunks of lone records come after the carved ones.
        let carved = self.chunk_offsets().len();
        let mut lone: Vec<Vec<u64>> = Vec::new();
        for record in self.lone_records() {
            let at = record
                .chunk
                .and_then(|chunk| usize::try_from(chunk).ok()?.checked_sub(carved));
            if let Some(at) = at {
                if lone.len() <= at {
                    lone.resize_with(at + 1, Vec::new);
                }
                lone[at].push(record.offset);
            }
        }
        let mut lone = lone.into_iter();
        self.chunk_origins()
            .map(|origin| match origin {
                ChunkOrigin::Carved(chunk) => ChunkSource::Carved {
                    offset: chunk.offset,
                    extents: chunk.extents.to_vec(),
                    compression: chunk.compression,
                    joined_by: chunk.joined_by,
                },
                ChunkOrigin::LoneRecords => ChunkSource::LoneRecords {
                    record_offsets: lone.next().unwrap_or_default(),
                },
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

impl<C: Carve + ?Sized> Carve for &mut C {
    fn read_chunk(&mut self, index: usize) -> EvtxResult<ChunkRead> {
        (**self).read_chunk(index)
    }

    fn chunk_sources(&self) -> Vec<RecordSource> {
        (**self).chunk_sources()
    }

    fn chunk_locations(&self) -> Vec<ChunkSource> {
        (**self).chunk_locations()
    }

    fn unreadable_bytes(&self) -> u64 {
        (**self).unreadable_bytes()
    }

    fn planning_losses(&self) -> LoneRecordLosses {
        (**self).planning_losses()
    }
}

/// An input of a rebuild.
enum Input<'a> {
    Evtx(EvtxInput<'a>),
    Carve(CarveInput<'a>),
}

impl<'a> Input<'a> {
    fn label(&self) -> &str {
        match self {
            Input::Evtx(input) => &input.label,
            Input::Carve(input) => &input.label,
        }
    }

    /// The report of the input, before it is read.
    fn report(&self) -> InputReport {
        let kind = match self {
            Input::Evtx(_) => InputKind::Evtx {
                damaged_file_header: false,
            },
            Input::Carve(_) => InputKind::Carve {
                unreadable_bytes: 0,
                chunk_provenance: Vec::new(),
            },
        };
        InputReport::new(self.label().to_owned(), kind)
    }

    /// The kind of input, as a record's flags say it.
    fn flags(&self) -> Flags {
        match self {
            Input::Evtx(_) => Flags::EVTX,
            Input::Carve(_) => Flags::CARVE,
        }
    }

    /// The carve of a carve input, once it is created.
    fn carve(&mut self) -> Option<&mut (dyn Carve + 'a)> {
        match self {
            Input::Carve(input) => input.carve(),
            Input::Evtx(_) => None,
        }
    }
}

/// A rebuild of the logs in one or more inputs (see the [module docs](self)).
///
/// With no inputs, a rebuild writes no logs, and [`write_to`](Self::write_to) writes only a
/// report that lists none.
///
/// # Memory
///
/// A rebuild reads each input twice. Between the reads it keeps an index entry of 48 bytes for
/// each record found, until the records are written: 480 MB for ten million records, whether
/// the files go to a directory or into memory. It also keeps up to 512 chunks of the inputs
/// (32 MiB), and the templates and names of the chunks being written (up to 16 MiB). It does not
/// keep the records themselves. [`write_to_memory`](Self::write_to_memory) holds the files
/// written as well.
///
/// ```no_run
/// use evtx::carve::CarvedEvtx;
/// use evtx::rebuild::{CarveInput, EvtxInput, Rebuild};
/// use std::fs::File;
///
/// // A damaged log and a carve of a disk image, with copies of each other's records.
/// let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
/// let rebuilt = Rebuild::new()
///     .evtx(EvtxInput::from_path("Security.evtx"))
///     .carve(CarveInput::new("disk.img", &mut carved))
///     .recover_records(true)
///     .write_to_memory()?;
/// for file in &rebuilt.files {
///     eprintln!("{}: {} bytes", file.file_name, file.bytes.len());
/// }
/// for log in &rebuilt.report.logs {
///     let found = log.found_in();
///     eprintln!("{:?}: {} records found only in the carve", log.name, found.carve_only);
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct Rebuild<'a> {
    inputs: Vec<Input<'a>>,
    /// How the parser reads the inputs. Only the options that `Rebuild` sets differ from the
    /// defaults, so that what a record is compared and named by does not depend on any
    /// presentation setting.
    settings: ParserSettings,
    chunk_provenance: bool,
}

impl fmt::Debug for Rebuild<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let settings = &self.settings;
        f.debug_struct("Rebuild")
            .field("inputs", &self.inputs.len())
            .field("recover_records", &settings.should_recover_records())
            .field("validate_checksums", &settings.validate_checksums)
            .field("threads", &settings.get_num_threads())
            .field("ansi_codec", &settings.get_ansi_codec().name())
            .field("chunk_provenance", &self.chunk_provenance)
            .finish()
    }
}

impl Default for Rebuild<'_> {
    fn default() -> Self {
        let settings = ParserSettings::default();
        // As many threads as there are CPUs, as `threads(0)` asks.
        #[cfg(feature = "multithreading")]
        let settings = settings.num_threads(0);
        Rebuild {
            inputs: Vec::new(),
            settings,
            chunk_provenance: false,
        }
    }
}

impl<'a> Rebuild<'a> {
    /// Creates a rebuild with no inputs. By default, it takes no records from chunk slack,
    /// reads chunks whose CRC32s do not match, uses as many threads as there are CPUs, and
    /// decodes ANSI strings as windows-1252.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds an EVTX file as an input.
    pub fn evtx(mut self, input: EvtxInput<'a>) -> Self {
        self.inputs.push(Input::Evtx(input));
        self
    }

    /// Adds a carve as an input.
    pub fn carve(mut self, input: CarveInput<'a>) -> Self {
        self.inputs.push(Input::Carve(input));
        self
    }

    /// Sets whether to also take the records in the slack of each chunk, past its records, as
    /// the parser does with `ParserSettings::recover_records`.
    pub fn recover_records(mut self, recover_records: bool) -> Self {
        self.settings = self.settings.recover_records(recover_records);
        self
    }

    /// Sets whether to skip the records of a chunk whose CRC32s do not match, as the parser
    /// does with `ParserSettings::validate_checksums`.
    pub fn validate_checksums(mut self, validate_checksums: bool) -> Self {
        self.settings = self.settings.validate_checksums(validate_checksums);
        self
    }

    /// Sets the number of threads that parse the inputs: 0 (the default) for as many as there
    /// are CPUs. Without the `multithreading` feature, one thread is used.
    pub fn threads(mut self, threads: usize) -> Self {
        self.settings = self.settings.num_threads(threads);
        self
    }

    /// Sets the code page used to decode ANSI strings. It affects log names and the detection
    /// of copies, because both use the rendered text.
    pub fn ansi_codec(mut self, ansi_codec: AnsiCodec) -> Self {
        self.settings = self.settings.ansi_codec(ansi_codec);
        self
    }

    /// Sets whether the report lists, for each carve, the records found in each of its chunks,
    /// and how many of them no EVTX input has (see [`InputKind::Carve`]). Off by default,
    /// because a carve of a large disk image has thousands of chunks.
    pub fn chunk_provenance(mut self, chunk_provenance: bool) -> Self {
        self.chunk_provenance = chunk_provenance;
        self
    }

    /// Writes the files into `dir`, which is created if it does not exist, and then the
    /// report, [`REPORT_FILE_NAME`]. Returns the report.
    ///
    /// The report's name is reserved before any input is read. So a rebuild into a directory
    /// that already contains a report fails at once, unless `dir` allows replacing it.
    ///
    /// # Errors
    ///
    /// Fails if the directory or a file cannot be written, or if an input that was read once
    /// cannot be read again. The error contains the report of the files that are complete.
    /// That report is also written into the directory when that is possible.
    pub fn write_to(self, dir: &OutputDir) -> Result<RebuildReport, RebuildError> {
        let fail = |kind| RebuildError {
            kind,
            report: Box::default(),
            files: Vec::new(),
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
            .filter_map(|input| match input {
                Input::Evtx(input) => input.path.as_deref(),
                Input::Carve(input) => input.path.as_deref(),
            })
            .collect();
        let mut publisher = Publisher::new(dir, &paths)
            .map_err(|(path, source)| fail(RebuildErrorKind::Protect { path, source }))?;
        let report_path = dir.path.join(REPORT_FILE_NAME);
        let report_file = publisher.begin(REPORT_FILE_NAME).map_err(|source| {
            fail(RebuildErrorKind::Write {
                path: report_path.clone(),
                source,
            })
        })?;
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
                files: Vec::new(),
            }),
            (Err(error), _) => Err(error),
        }
    }

    /// Writes the files into memory. Returns them with the report.
    ///
    /// # Errors
    ///
    /// Fails if an input that was read once cannot be read again. The error holds the files
    /// that are complete ([`RebuildError::files`]).
    pub fn write_to_memory(self) -> Result<MemoryRebuild, RebuildError> {
        let mut sink = MemorySink::default();
        match self.run(&mut sink, LIMITS) {
            Ok(report) => Ok(MemoryRebuild {
                report,
                files: sink.files,
            }),
            Err(error) => Err(RebuildError {
                files: sink.files,
                ..error
            }),
        }
    }

    /// Rebuilds the logs of the inputs into `sink`, within `limits`.
    fn run<S: Sink>(self, sink: &mut S, limits: Limits) -> Result<RebuildReport, RebuildError> {
        let Rebuild {
            mut inputs,
            settings,
            chunk_provenance,
        } = self;
        let mut index = Index::default();
        index.report.inputs = inputs.iter().map(Input::report).collect();
        let written = if inputs.len() > MAX_INPUTS {
            Err(RebuildErrorKind::TooManyInputs)
        } else {
            let seeds = index_inputs(
                &mut inputs,
                settings,
                limits.seeds,
                chunk_provenance,
                &mut index,
            );
            dedup_copies(&mut index, chunk_provenance);
            assign_generations(&mut index);
            write_logs(&mut inputs, &mut index, seeds, sink, limits)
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
                    files: Vec::new(),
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
    pub file_name: String,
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

/// Files known by their identity, which is found again under any of their names (a hard link,
/// another spelling), without holding them open.
///
/// On Unix a file is known by its device and inode, read when it is added. Elsewhere a file can
/// be told apart only by a handle that holds it open, so a file is known by its path, and the
/// handles are opened only while a file is looked for: a rebuild of thousands of inputs does not
/// hold thousands of files open. A file added with its length is compared only with files of
/// that length.
#[derive(Default)]
struct KnownFiles {
    #[cfg(unix)]
    ids: HashMap<(u64, u64), PathBuf>,
    #[cfg(not(unix))]
    files: Vec<(PathBuf, Option<u64>)>,
}

impl KnownFiles {
    /// Adds the file at `path`. A file that does not exist is not added: it can't be replaced.
    /// `len` is the file's length, if it is known not to change.
    fn add(&mut self, path: &Path, len: Option<u64>) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let _ = len;
            match std::fs::metadata(path) {
                Ok(meta) => {
                    self.ids
                        .insert((meta.dev(), meta.ino()), path.to_path_buf());
                    Ok(())
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            }
        }
        #[cfg(not(unix))]
        {
            self.files.push((path.to_path_buf(), len));
            Ok(())
        }
    }

    /// Returns a path of the known file that `target` is, if it is one. A `target` that does not
    /// exist is none.
    fn find(&self, target: &Path) -> io::Result<Option<&Path>> {
        let meta = match std::fs::metadata(target) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Ok(self
                .ids
                .get(&(meta.dev(), meta.ino()))
                .map(PathBuf::as_path))
        }
        #[cfg(not(unix))]
        {
            for (path, len) in &self.files {
                if len.is_some_and(|len| len != meta.len()) {
                    continue;
                }
                match same_file::is_same_file(target, path) {
                    Ok(true) => return Ok(Some(path)),
                    Ok(false) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            Ok(None)
        }
    }
}

/// Whether `file`, which is open, is the file at `path`.
fn is_file_at(file: &File, path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (ours, there) = (file.metadata()?, std::fs::metadata(path)?);
        Ok((ours.dev(), ours.ino()) == (there.dev(), there.ino()))
    }
    #[cfg(not(unix))]
    {
        let ours = same_file::Handle::from_file(file.try_clone()?)?;
        Ok(ours == same_file::Handle::from_path(path)?)
    }
}

/// The error of a file that may not be replaced because this rebuild wrote it already, under a
/// name that the file system takes to be the same. The file is begun again under another name.
#[derive(Debug, thiserror::Error)]
#[error("{} is {}, which this rebuild wrote", target.display(), written.display())]
struct WrittenAlready {
    target: PathBuf,
    written: PathBuf,
}

/// Whether `err` is a [`WrittenAlready`].
fn is_written_already(err: &io::Error) -> bool {
    err.get_ref()
        .is_some_and(|inner| inner.is::<WrittenAlready>())
}

/// Writes files into an [`OutputDir`], never over a protected file, nor over a file that it
/// wrote itself.
struct Publisher<'d> {
    dir: &'d OutputDir,
    /// The files that may not be replaced.
    protected: KnownFiles,
    /// The files committed.
    committed: KnownFiles,
    random: std::hash::RandomState,
    attempt: u64,
    /// For tests: called with the target just before a file is published there.
    #[cfg(test)]
    before_publish: Option<Box<dyn FnMut(&Path)>>,
    /// For tests: the name on disk of each file name, to stand in for a file system that takes
    /// two names to be the same.
    #[cfg(test)]
    name_on_disk: Option<fn(&str) -> String>,
}

impl<'d> Publisher<'d> {
    /// A publisher into `dir` that protects its files and `inputs`, which are found now: a
    /// file that does not exist can't be replaced. With [`OnExisting::Fail`] no file is
    /// replaced, so none needs to be found.
    ///
    /// # Errors
    ///
    /// Fails, with the path, if it can't be told whether a file to protect exists.
    fn new(dir: &'d OutputDir, inputs: &[&Path]) -> Result<Self, (PathBuf, io::Error)> {
        let mut protected = KnownFiles::default();
        if dir.on_existing == OnExisting::Replace {
            for path in dir
                .protected
                .iter()
                .map(PathBuf::as_path)
                .chain(inputs.iter().copied())
            {
                protected
                    .add(path, None)
                    .map_err(|err| (path.to_path_buf(), err))?;
            }
        }
        Ok(Publisher {
            dir,
            protected,
            committed: KnownFiles::default(),
            random: std::hash::RandomState::new(),
            attempt: 0,
            #[cfg(test)]
            before_publish: None,
            #[cfg(test)]
            name_on_disk: None,
        })
    }

    /// The path of the file `name` in the directory.
    fn target(&self, name: &str) -> PathBuf {
        #[cfg(test)]
        if let Some(name_on_disk) = self.name_on_disk {
            return self.dir.path.join(name_on_disk(name));
        }
        self.dir.path.join(name)
    }

    /// Fails if the file at `target` exists and may not be replaced: a protected file, a file
    /// that this publisher committed ([`WrittenAlready`]), or any file under
    /// [`OnExisting::Fail`].
    fn check_target(&self, target: &Path) -> io::Result<()> {
        if let Some(written) = self.committed.find(target)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                WrittenAlready {
                    target: target.to_path_buf(),
                    written: written.to_path_buf(),
                },
            ));
        }
        match self.dir.on_existing {
            OnExisting::Fail => match std::fs::symlink_metadata(target) {
                Ok(_) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists already", target.display()),
                )),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            },
            OnExisting::Replace => match self.protected.find(target)? {
                Some(path) => Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "{} is {}, which may not be replaced",
                        target.display(),
                        path.display()
                    ),
                )),
                None => Ok(()),
            },
        }
    }

    /// Puts the complete file at `staging` in place at `target`, as [`OutputDir`] says.
    fn publish(&self, staging: &Path, target: &Path) -> io::Result<()> {
        match self.dir.on_existing {
            OnExisting::Replace => std::fs::rename(staging, target),
            OnExisting::Fail => match std::fs::hard_link(staging, target) {
                Ok(()) => {
                    if let Err(err) = std::fs::remove_file(staging) {
                        log::warn!(
                            "rebuild: {}, a second name of {}, could not be removed: {err}",
                            staging.display(),
                            target.display()
                        );
                    }
                    Ok(())
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
                // A file system without hard links (FAT, exFAT, some network shares): the
                // file is copied into a new file, which is created only if no file is there.
                Err(err) => {
                    log::debug!(
                        "rebuild: no hard link for {} ({err}): copying it into place",
                        target.display()
                    );
                    copy_new(staging, target)?;
                    let _ = std::fs::remove_file(staging);
                    Ok(())
                }
            },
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

/// Copies the file at `from` into a new file at `to`, which must not exist. A copy that fails
/// is removed, if the file at `to` is still the one created.
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    let mut out = File::options().write(true).create_new(true).open(to)?;
    let copied = io::copy(&mut File::open(from)?, &mut out).and_then(|_| out.sync_all());
    if let Err(err) = copied {
        if is_file_at(&out, to).unwrap_or(false) {
            drop(out);
            let _ = std::fs::remove_file(to);
        }
        return Err(err);
    }
    Ok(())
}

/// A file being written under a temporary name in its directory (see [`OutputDir`]). Dropped
/// before it is committed, it is removed.
struct StagedFile {
    /// The file, until it is committed.
    file: Option<File>,
    staging: PathBuf,
    target: PathBuf,
    committed: bool,
}

impl StagedFile {
    fn file(&mut self) -> io::Result<&mut File> {
        self.file
            .as_mut()
            .ok_or_else(|| io::Error::other("the file is closed"))
    }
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
        let target = self.target(name);
        // Checked again when the file is published: this fails before it is written.
        self.check_target(&target)?;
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
                    return Ok(StagedFile {
                        file: Some(file),
                        staging,
                        target,
                        committed: false,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("no free temporary name for {}", target.display()),
        ))
    }

    fn commit(&mut self, mut file: StagedFile) -> io::Result<()> {
        let mut out = file
            .file
            .take()
            .expect("a staged file is open until it is committed");
        out.flush()?;
        out.sync_all()?;
        let len = out.metadata()?.len();
        // A file that is open can't be renamed over on every system.
        drop(out);
        self.check_target(&file.target)?;
        #[cfg(test)]
        if let Some(before_publish) = &mut self.before_publish {
            before_publish(&file.target);
        }
        self.publish(&file.staging, &file.target)?;
        file.committed = true;
        self.committed.add(&file.target, Some(len))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.target(name)
    }
}

impl Write for StagedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file()?.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file()?.flush()
    }
}

impl Seek for StagedFile {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.file()?.seek(pos)
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        drop(self.file.take());
        if let Err(err) = std::fs::remove_file(&self.staging)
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
            file_name: file.name,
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
    /// Its kind of input, and [`Flags::PAST_LOG_LIMIT`]. Once copies are dropped, the record
    /// kept has the kinds of input of all its copies.
    flags: Flags,
}

impl Entry {
    /// Where it is: no other record is there.
    fn place(&self) -> RecordPlace {
        (self.input, self.chunk, self.binxml_offset)
    }
}

/// Where a record is: its input, chunk and BinXML offset.
type RecordPlace = (u16, u64, u16);

/// How many of the copies dropped of a record are kept to write instead of the copy kept, if
/// it can't be written: a record found in more places is written from one of its first 8.
const MAX_ALTERNATES: usize = 7;

/// A copy of a record, dropped for a better one, kept to write instead if that one can't be
/// written: where it is. 16 bytes.
#[derive(Debug, Clone, Copy)]
struct Alternate {
    chunk: u64,
    input: u16,
    binxml_offset: u16,
    binxml_len: u16,
    source: RecordSource,
}

impl Alternate {
    fn of(entry: &Entry) -> Self {
        Alternate {
            chunk: entry.chunk,
            input: entry.input,
            binxml_offset: entry.binxml_offset,
            binxml_len: entry.binxml_len,
            source: entry.source,
        }
    }

    /// `kept`, as found here.
    fn instead_of(&self, kept: &Entry) -> Entry {
        Entry {
            chunk: self.chunk,
            input: self.input,
            binxml_offset: self.binxml_offset,
            binxml_len: self.binxml_len,
            source: self.source,
            ..*kept
        }
    }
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
    /// The copies to write instead of a record kept that can't be written, by the place of the
    /// record kept, in the order in which they are preferred: up to [`MAX_ALTERNATES`] for each
    /// record found more than once, 16 bytes each and the map's own.
    alternates: HashMap<RecordPlace, Box<[Alternate]>>,
    /// The key of the hashes of what records render.
    key: std::hash::RandomState,
    /// The key of the fingerprints of chunks ([`chunk_fingerprint`]).
    chunk_key: ahash::RandomState,
    /// The fingerprint of each chunk that has records to read again ([`chunk_fingerprint`]).
    fingerprints: HashMap<ChunkPlace, u64>,
    /// Where each chunk of each carve came from, by input, for [`Rebuild::chunk_provenance`].
    chunk_locations: HashMap<usize, Vec<ChunkSource>>,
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

/// The bytes of a chunk of an input, hashed with aHash under a key chosen for each run, so that
/// a chunk read again can be told to be the one that the first read indexed: its records, and
/// the names and templates that they use, wherever in the chunk they are. A chunk that changed
/// between the reads hashes the same with a chance of about 2^-64.
fn chunk_fingerprint(key: &ahash::RandomState, data: &[u8]) -> u64 {
    let mut hasher = key.build_hasher();
    hasher.write(data);
    hasher.finish()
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
    left_out: LeftOutRecords,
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
    /// The chunk's bytes hashed ([`chunk_fingerprint`]), when it has records to read again from
    /// the input. A chunk of lone records has none: the carve checks each record that it
    /// writes again against what it found.
    fingerprint: Option<u64>,
}

/// What the first read learns about an input outside its chunks.
enum InputNote {
    /// The input could not be opened, or it is not an EVTX file.
    Error { input: usize, error: String },
    /// Its file header could not be read.
    DamagedHeader { input: usize },
    /// A carve was created.
    Carved {
        input: usize,
        unreadable_bytes: u64,
        /// Where each of its chunks came from, if the report lists it.
        locations: Vec<ChunkSource>,
        /// The lone records that it left out before any chunk was read.
        lost: LoneRecordLosses,
    },
    /// The lone records that a carve left out of a chunk with no records to index.
    LeftOut {
        input: usize,
        left_out: LeftOutRecords,
    },
}

/// A chunk of an input, read in the first read to be read again in the second: the bytes of a
/// chunk of lone records, which a carve writes anew on each read.
struct Seed {
    place: ChunkPlace,
    data: Vec<u8>,
    left_out: LeftOutRecords,
}

/// The chunks of the inputs, one input after the other, read on the caller's thread for the
/// first read. An input given by its path or a closure is opened when its turn comes and
/// closed after.
struct FirstRead<'i, 'a> {
    inputs: &'i mut [Input<'a>],
    notes: Vec<InputNote>,
    seeds: Vec<Seed>,
    /// How many chunks may be kept in `seeds`.
    max_seeds: usize,
    next_input: usize,
    reading: Option<Reading>,
    validate_checksums: bool,
    /// Whether the report lists where each chunk of each carve came from.
    chunk_provenance: bool,
}

/// The input being read.
enum Reading {
    Evtx(EvtxReading),
    Carve(CarveReading),
}

struct EvtxReading {
    input: usize,
    next: u64,
    /// The whole chunks after its file header.
    whole_chunks: u64,
    /// Its file header could not be read.
    damaged: bool,
    /// A chunk was found in it.
    found: bool,
}

struct CarveReading {
    input: usize,
    next: usize,
    sources: Vec<RecordSource>,
}

type ReadChunk = (EvtxResult<EvtxChunkData>, u64, ChunkTag);

impl FirstRead<'_, '_> {
    /// Starts reading input `number`, or notes why it can't be read.
    fn start(&mut self, number: usize) -> Option<Reading> {
        let started = match &mut self.inputs[number] {
            Input::Evtx(input) => start_evtx(input).map(|(whole_chunks, damaged)| {
                Reading::Evtx(EvtxReading {
                    input: number,
                    next: 0,
                    whole_chunks,
                    damaged,
                    found: false,
                })
            }),
            Input::Carve(input) => input.open().map_err(EvtxError::from).map(|carved| {
                self.notes.push(InputNote::Carved {
                    input: number,
                    unreadable_bytes: carved.unreadable_bytes(),
                    locations: if self.chunk_provenance {
                        carved.chunk_locations()
                    } else {
                        Vec::new()
                    },
                    lost: carved.planning_losses(),
                });
                Reading::Carve(CarveReading {
                    input: number,
                    next: 0,
                    sources: carved.chunk_sources(),
                })
            }),
        };
        started
            .map_err(|err| {
                // An input that opened and failed to start is closed.
                if let Input::Evtx(input) = &mut self.inputs[number] {
                    input.close();
                }
                self.notes.push(InputNote::Error {
                    input: number,
                    error: error_chain(&err),
                })
            })
            .ok()
    }

    /// The next chunk of the EVTX input being read.
    fn next_evtx(
        inputs: &mut [Input<'_>],
        reading: &mut EvtxReading,
        validate_checksums: bool,
    ) -> Option<ReadChunk> {
        let Input::Evtx(input) = &mut inputs[reading.input] else {
            return None;
        };
        let mut reader = input.reader().ok()?;
        let (chunk, number) = find_next_chunk(
            &mut reader,
            reading.next..u64::MAX,
            reading.whole_chunks,
            validate_checksums,
        )?;
        reading.next = number.saturating_add(1);
        reading.found = true;
        let tag = ChunkTag {
            input: reading.input as u16,
            source: RecordSource::Chunk,
            left_out: LeftOutRecords::default(),
        };
        Some((chunk, number, tag))
    }

    /// The next chunk of the carve being read. A chunk of lone records is kept to be read
    /// again from memory, while there is room for it: a carve writes such a chunk anew each
    /// time it is read, which costs more than a copy.
    fn next_carve(&mut self, reading: &mut CarveReading) -> Option<ReadChunk> {
        let carved = self.inputs[reading.input].carve()?;
        loop {
            let &source = reading.sources.get(reading.next)?;
            let number = reading.next;
            reading.next += 1;
            let place = ChunkPlace {
                input: reading.input as u16,
                chunk: number as u64,
            };
            let (chunk, left_out) = match carved.read_chunk(number) {
                Ok(read) => {
                    if read.is_lone() && self.seeds.len() < self.max_seeds {
                        let (data, left_out) = (read.bytes().to_vec(), read.left_out().clone());
                        self.seeds.push(Seed {
                            place,
                            data,
                            left_out,
                        });
                    }
                    read.parse(self.validate_checksums)
                }
                Err(err) => (Err(err), LeftOutRecords::default()),
            };
            match chunk {
                Ok(None) if !left_out.is_empty() => self.notes.push(InputNote::LeftOut {
                    input: reading.input,
                    left_out,
                }),
                Ok(None) => {}
                Ok(Some(chunk)) => {
                    let tag = ChunkTag {
                        input: place.input,
                        source,
                        left_out,
                    };
                    return Some((Ok(chunk), place.chunk, tag));
                }
                Err(err) => {
                    let tag = ChunkTag {
                        input: place.input,
                        source,
                        left_out,
                    };
                    return Some((Err(err), place.chunk, tag));
                }
            }
        }
    }

    /// Ends the reading of an input: an input that can be opened again is closed.
    fn finish(&mut self, reading: Reading) {
        let Reading::Evtx(reading) = reading else {
            return;
        };
        if let Input::Evtx(input) = &mut self.inputs[reading.input] {
            input.close();
        }
        if reading.damaged {
            let input = reading.input;
            self.notes.push(if reading.found {
                InputNote::DamagedHeader { input }
            } else {
                InputNote::Error {
                    input,
                    error: "its file header can't be read and no chunk follows it: it is not \
                            an EVTX file"
                        .to_owned(),
                }
            });
        }
    }
}

/// Opens an EVTX input and reads its file header. Returns how many whole chunks follow the
/// header, and whether the header could not be read: then the chunks are read anyway at their
/// fixed offsets after where the header would be.
fn start_evtx(input: &mut EvtxInput<'_>) -> EvtxResult<(u64, bool)> {
    let mut reader = input.reader()?;
    reader.seek(SeekFrom::Start(0))?;
    let header = EvtxFileHeader::from_stream(&mut reader);
    let stream_len = ReadSeek::stream_len(&mut reader)?;
    let (header_size, damaged) = match header {
        Ok(header) => {
            if !header.validate_checksum() {
                log::warn!(
                    "rebuild: {}: the file header's CRC32 does not match; reading the file anyway",
                    input.label
                );
            }
            (u64::from(header.header_block_size), false)
        }
        Err(err) => {
            log::debug!(
                "rebuild: {}: the file header can't be read ({err}); reading the chunks anyway",
                input.label
            );
            (EVTX_FILE_HEADER_SIZE as u64, true)
        }
    };
    let chunk_data = match stream_len.checked_sub(header_size) {
        Some(len) => len,
        None if damaged => 0,
        None => {
            return Err(EvtxError::calculation_error(format!(
                "Could not calculate valid chunk count because stream size is less than evtx \
                 header block size. (stream_size: {stream_len}, header_block_size: \
                 {header_size})"
            )));
        }
    };
    Ok((chunk_data / EVTX_CHUNK_SIZE as u64, damaged))
}

impl Iterator for FirstRead<'_, '_> {
    type Item = ReadChunk;

    fn next(&mut self) -> Option<ReadChunk> {
        loop {
            let Some(mut reading) = self.reading.take() else {
                let number = self.next_input;
                if number == self.inputs.len() {
                    return None;
                }
                self.next_input += 1;
                self.reading = self.start(number);
                continue;
            };
            let chunk = match &mut reading {
                Reading::Evtx(evtx) => Self::next_evtx(self.inputs, evtx, self.validate_checksums),
                Reading::Carve(carve) => self.next_carve(carve),
            };
            if chunk.is_some() {
                self.reading = Some(reading);
                return chunk;
            }
            self.finish(reading);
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
/// templates compiled. Returns up to `max_seeds` of the chunks of lone records read, to be read
/// again from memory.
fn index_inputs(
    inputs: &mut [Input<'_>],
    settings: ParserSettings,
    max_seeds: usize,
    chunk_provenance: bool,
    index: &mut Index,
) -> Vec<Seed> {
    let kinds: Vec<Flags> = inputs.iter().map(Input::flags).collect();
    let mut read = FirstRead {
        validate_checksums: settings.validate_checksums,
        chunk_provenance,
        inputs,
        notes: Vec::new(),
        seeds: Vec::new(),
        max_seeds,
        next_input: 0,
        reading: None,
    };
    // One key for every thread and input, so that copies hash the same; another for each run.
    let (key, chunk_key) = (index.key.clone(), index.chunk_key.clone());
    let chunks = chunk_pipeline_over(
        Arc::new(settings),
        &mut read,
        |err, tag: ChunkTag| Err((err, tag)),
        move |chunk, tag| Ok(index_chunk(chunk, &key, &chunk_key, tag)),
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
    for note in read.notes {
        match note {
            InputNote::Error { input, error } => {
                let report = &mut index.report.inputs[input];
                log::warn!(
                    "rebuild: {}: the input can't be read: {error}",
                    report.label
                );
                report.error = Some(error);
            }
            InputNote::DamagedHeader { input } => {
                let report = &mut index.report.inputs[input];
                log::warn!(
                    "rebuild: {}: the file header can't be read; reading the chunks after it",
                    report.label
                );
                if let InputKind::Evtx {
                    damaged_file_header,
                } = &mut report.kind
                {
                    *damaged_file_header = true;
                }
            }
            InputNote::LeftOut { input, left_out } => {
                index.report.inputs[input].lose_left_out(&left_out);
            }
            InputNote::Carved {
                input,
                unreadable_bytes,
                locations,
                lost,
            } => {
                index.chunk_locations.insert(input, locations);
                let report = &mut index.report.inputs[input];
                if let InputKind::Carve {
                    unreadable_bytes: unreadable,
                    ..
                } = &mut report.kind
                {
                    *unreadable = unreadable_bytes;
                }
                for (loss, n) in lost.by_reason() {
                    report.found(n);
                    report.count(Fate::Lost(Loss::LoneRecord(loss)), n);
                }
            }
        }
    }
    read.seeds
}

/// Adds what the first read found in `chunk` to `index`.
fn add_chunk(index: &mut Index, chunk: ChunkIndex, kinds: &[Flags]) {
    let input = chunk.tag.input;
    let report = &mut index.report.inputs[usize::from(input)];
    report.lose_left_out(&chunk.tag.left_out);
    for (loss, why) in &chunk.lost {
        report.lose_found(*loss, Some(format_args!("chunk {}: {why}", chunk.number)));
    }
    report.found(chunk.records.len() as u64);
    if let Some(fingerprint) = chunk.fingerprint {
        let place = ChunkPlace {
            input,
            chunk: chunk.number,
        };
        index.fingerprints.insert(place, fingerprint);
    }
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
                if Some(log) == index.unknown {
                    (log, kind | Flags::PAST_LOG_LIMIT)
                } else {
                    (log, kind)
                }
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
    chunk_key: &ahash::RandomState,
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
        fingerprint: None,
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
            Err(err) if index.tag.left_out.explains(&err) => continue,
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
            .checked_sub(EVTX_RECORD_HEADER_SIZE)
            .and_then(|at| record_header(data, at))
            .map(|header| header.filetime);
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
    if !index.records.is_empty() && index.tag.source != RecordSource::LoneRecord {
        index.fingerprint = Some(chunk_fingerprint(chunk_key, data));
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

/// Drops the copies of each record, keeping the one from the best place (see the [module
/// docs](self)). The record kept has the kinds of input of all its copies. With
/// `chunk_provenance`, counts the records of each chunk of each carve.
fn dedup_copies(index: &mut Index, chunk_provenance: bool) {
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
    let count_chunks = chunk_provenance
        && reports
            .iter()
            .any(|report| matches!(report.kind, InputKind::Carve { .. }));
    // The records of each chunk of each carve, and those of them that no EVTX input has.
    let mut carved: HashMap<(u16, u64), (u64, u64)> = HashMap::new();
    let alternates = &mut index.alternates;
    for group in entries.chunk_by_mut(copies) {
        let kinds = group
            .iter()
            .fold(Flags::default(), |kinds, e| kinds | e.flags)
            .kinds();
        if count_chunks {
            let carve_only = u64::from(!kinds.contains(Flags::EVTX));
            // Each copy's own kind of input, before the one kept takes all of them.
            for e in group.iter().filter(|e| e.flags.contains(Flags::CARVE)) {
                let counts = carved.entry((e.input, e.chunk)).or_default();
                counts.0 += 1;
                counts.1 += carve_only;
            }
        }
        group[0].flags |= kinds;
        for copy in &group[1..] {
            reports[usize::from(copy.input)].count(Fate::Duplicate, 1);
        }
        // The next best copies, to write if the first can't be: one counted as a copy dropped
        // is counted as written instead then.
        if group.len() > 1 {
            let copies = group[1..].iter().take(MAX_ALTERNATES).map(Alternate::of);
            alternates.insert(group[0].place(), copies.collect());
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
    for ((input, chunk), (records, carve_only)) in carved {
        let input = usize::from(input);
        let source = index
            .chunk_locations
            .get_mut(&input)
            .and_then(|locations| locations.get_mut(usize::try_from(chunk).ok()?))
            .map(|source| {
                std::mem::replace(
                    source,
                    ChunkSource::LoneRecords {
                        record_offsets: Vec::new(),
                    },
                )
            });
        if let (
            InputKind::Carve {
                chunk_provenance, ..
            },
            Some(source),
        ) = (&mut index.report.inputs[input].kind, source)
        {
            chunk_provenance.push(CarvedChunkRecords {
                chunk,
                source,
                records,
                carve_only,
            });
        }
    }
    index.chunk_locations.clear();
}

/// Gives each record its generation (see the [module docs](self)), and sorts the records by
/// log, generation and ID, with the records left out of each log last. The copies must be
/// dropped first ([`dedup_copies`]).
fn assign_generations(index: &mut Index) {
    let entries = &mut index.entries;
    let reports = &mut index.report.inputs;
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
    if let [entry] = group {
        // Most IDs are found once: the nearest generation, the first of equals.
        entry.generation = generations
            .iter()
            .enumerate()
            .min_by_key(|&(g, generation)| (cost(generation, entry), g))
            .map(|(g, _)| generation_number(g));
    } else {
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
                Some(format_args!(
                    "record {} is left out: its log has {MAX_GENERATIONS} generations, or all \
                     logs have {MAX_FILES}",
                    entry.id
                )),
            );
        }
    }
}

/// The chunks of the inputs read again, the least recently used replaced first.
struct ChunkCache {
    slots: Vec<CachedChunk>,
    by_place: HashMap<ChunkPlace, usize>,
    /// What each chunk read again must hash to ([`chunk_fingerprint`]), under `key`.
    fingerprints: HashMap<ChunkPlace, u64>,
    key: ahash::RandomState,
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
    left_out: LeftOutRecords,
    /// Whether it is not what the first read indexed: its records can't be written.
    changed: bool,
    used: u64,
}

/// The source of an error reading a chunk of an input again.
fn read_error(err: EvtxError) -> io::Error {
    match err {
        EvtxError::FailedToParseChunk { source, .. } => match *source {
            ChunkError::FailedToReadChunk(err) => err,
            source => io::Error::other(source),
        },
        err => io::Error::other(err),
    }
}

impl ChunkCache {
    /// A cache that holds the chunks `seeds` until they are replaced, and checks each chunk
    /// that it reads against its fingerprint in `fingerprints`, hashed under `key`.
    fn new(
        seeds: Vec<Seed>,
        fingerprints: HashMap<ChunkPlace, u64>,
        key: ahash::RandomState,
    ) -> Self {
        let mut cache = ChunkCache {
            slots: Vec::new(),
            by_place: HashMap::new(),
            fingerprints,
            key,
            clock: 0,
            open: Vec::new(),
        };
        for seed in seeds.into_iter().take(CHUNK_CACHE) {
            cache.by_place.insert(seed.place, cache.slots.len());
            cache.slots.push(CachedChunk {
                place: seed.place,
                data: seed.data,
                left_out: seed.left_out,
                changed: false,
                used: 0,
            });
        }
        cache
    }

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
        let changed = self
            .fingerprints
            .get(&place)
            .is_some_and(|&fingerprint| chunk_fingerprint(&self.key, &data) != fingerprint);
        if changed {
            log::warn!(
                "rebuild: {}: chunk {} changed after it was first read: its records are not \
                 written",
                inputs[usize::from(place.input)].label(),
                place.chunk
            );
        }
        let chunk = CachedChunk {
            place,
            data,
            left_out,
            changed,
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
    ) -> Result<(Vec<u8>, LeftOutRecords), RebuildErrorKind> {
        let number = usize::from(place.input);
        let read_err = |input: &Input<'_>, source| RebuildErrorKind::ReadInput {
            input: input.label().to_owned(),
            chunk: place.chunk,
            source,
        };
        if let input @ Input::Carve(_) = &mut inputs[number] {
            let chunk = usize::try_from(place.chunk).unwrap_or(usize::MAX);
            let read = match input.carve() {
                Some(carved) => carved.read_chunk(chunk).map_err(read_error),
                None => Err(io::Error::other("the carve was not created")),
            };
            return read
                .map(ChunkRead::into_parts)
                .map_err(|source| read_err(input, source));
        }
        // The least recently used input that can be opened again is closed first.
        let opens = !self.open.contains(&number);
        if opens && self.open.len() >= OPEN_INPUTS {
            let oldest = self.open.remove(0);
            if let Input::Evtx(input) = &mut inputs[oldest] {
                input.close();
            }
        }
        let Input::Evtx(evtx) = &mut inputs[number] else {
            return Err(read_err(
                &inputs[number],
                io::Error::other("not an EVTX input"),
            ));
        };
        let reader = match evtx.reader() {
            Ok(reader) => reader,
            Err(source) => {
                return Err(RebuildErrorKind::OpenInput {
                    input: evtx.label.clone(),
                    source,
                });
            }
        };
        let data = read_chunk_bytes(&mut &mut *reader, place.chunk);
        self.open.retain(|&open| open != number);
        self.open.push(number);
        data.map(|data| (data, LeftOutRecords::default()))
            .map_err(|err| read_error(EvtxError::chunk(place.chunk, err)))
            .map_err(|source| read_err(&inputs[number], source))
    }
}

/// The templates and names of the records of the chunks being written, read from the chunks
/// of the inputs; each template once, by its contents. They are kept from one chunk of a file
/// to the next until they take half their limit.
struct ChunkContext {
    templates: TemplateSet,
    /// The template at each definition offset of each chunk read, or why it can't be read.
    defs: HashMap<(ChunkPlace, u32), Result<TemplateIndex, Fail>>,
    names: Names,
    /// What it may take (see [`ChunkContext::size`]): past that, no more templates are read.
    limit: usize,
}

impl ChunkContext {
    fn new(limit: usize) -> Self {
        ChunkContext {
            templates: TemplateSet::default(),
            defs: HashMap::new(),
            names: Names::as_parser_reads(),
            limit,
        }
    }

    /// About what it takes in memory, in bytes: its templates, the definition offsets and
    /// template hashes that find them, and its names.
    fn size(&self) -> usize {
        const DEF: usize =
            std::mem::size_of::<((ChunkPlace, u32), Result<TemplateIndex, Fail>)>() + 8;
        self.templates.bytes() + self.defs.len() * DEF + self.names.bytes()
    }

    fn is_over(&self) -> bool {
        self.size() > self.limit
    }

    /// Whether it should be read anew for the next chunk: it holds more than one chunk's
    /// records need, so that what it holds from earlier chunks never pushes one chunk's
    /// records past its limit.
    fn is_worn(&self) -> bool {
        self.size() > self.limit / 2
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
            .map(|template| self.context.templates.add(template))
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
    let Some(header) = record_header(chunk, start) else {
        return false;
    };
    chunk[start..].starts_with(EVTX_RECORD_MAGIC)
        && header.size as usize >= EVTX_RECORD_HEADER_SIZE + usize::from(entry.binxml_len)
        && header.event_record_id == entry.id
        && header.filetime == entry.filetime
}

/// How much the second pass may write into one file, and hold while it writes.
#[derive(Debug, Clone, Copy)]
struct Limits {
    /// Chunks in a file: past them, a generation goes on in another part.
    chunks: u64,
    /// What the templates and names read for the chunks being written may take (see
    /// [`ChunkContext::size`]).
    context: usize,
    /// How many chunks of lone records the first read keeps for the second (see [`Seed`]): at
    /// most as many as the second read's cache holds.
    seeds: usize,
}

/// The limits of a rebuild.
const LIMITS: Limits = Limits {
    chunks: MAX_CHUNKS,
    context: MAX_CHUNK_CONTEXT,
    seeds: CHUNK_CACHE,
};

/// The second pass: each generation of each log written as files.
fn write_logs<S: Sink>(
    inputs: &mut [Input<'_>],
    index: &mut Index,
    seeds: Vec<Seed>,
    sink: &mut S,
    limits: Limits,
) -> Result<(), RebuildErrorKind> {
    let mut writer = LogWriter {
        inputs,
        cache: ChunkCache::new(
            seeds,
            std::mem::take(&mut index.fingerprints),
            index.chunk_key.clone(),
        ),
        names: FileNames::default(),
        alternates: std::mem::take(&mut index.alternates),
        report: &mut index.report,
        limits,
        naming: LogNaming::default(),
    };
    let entries = std::mem::take(&mut index.entries);
    for log in entries.chunk_by(|a, b| a.log == b.log) {
        let past_log_limit = log
            .iter()
            .filter(|entry| entry.flags.contains(Flags::PAST_LOG_LIMIT))
            .count() as u64;
        writer.report.logs.push(RebuiltLog {
            name: index.logs[log[0].log as usize].clone(),
            generations: 0,
            files: Vec::new(),
            generations_not_written: 0,
            past_log_limit,
        });
        writer.naming = LogNaming::default();
        // The records left out are last, without a generation.
        for generation in log
            .chunk_by(|a, b| a.generation == b.generation)
            .filter(|generation| generation[0].generation.is_some())
        {
            let mut number = None;
            let mut part = NonZeroU32::MIN;
            let mut previous = None;
            let mut rest = generation;
            while !rest.is_empty() {
                let mut file = FileInProgress::new(number, part, previous, limits.context);
                let taken = writer.write_file(sink, &mut file, rest)?;
                rest = &rest[taken..];
                previous = file.stats.last;
                number = file.generation;
                writer.finish_file(sink, file)?;
                part = part.saturating_add(1);
            }
            if number.is_none()
                && let Some(log) = writer.report.logs.last_mut()
            {
                log::warn!(
                    "rebuild: none of the {} records of a generation of the log {:?} can be \
                     written: it has no file",
                    generation.len(),
                    log.name
                        .as_ref()
                        .map(|name| (&name.computer, &name.channel))
                );
                log.generations_not_written += 1;
            }
        }
    }
    Ok(())
}

/// How the files of the log being written are named.
#[derive(Default)]
struct LogNaming {
    /// The start of the names of its files, once one is written (see [`FileNames::base`]).
    base: Option<String>,
    /// How many of its generations have files so far.
    generations: u32,
}

/// What the second pass writes with.
struct LogWriter<'w, 'i> {
    inputs: &'w mut [Input<'i>],
    cache: ChunkCache,
    names: FileNames,
    report: &'w mut RebuildReport,
    /// The copies to write instead of records that can't be written ([`Index::alternates`]).
    alternates: HashMap<RecordPlace, Box<[Alternate]>>,
    limits: Limits,
    /// How the files of the log being written are named.
    naming: LogNaming,
}

/// What became of a copy of a record offered to the file being written.
enum CopyOffered {
    /// It was taken, or the file is full.
    Done(Offered),
    /// That copy can't be written, for this reason: another can be.
    Failed(Loss, String),
}

/// A record's ID and timestamp as its record header holds them.
#[derive(Debug, Clone, Copy)]
struct RawPoint {
    id: u64,
    filetime: u64,
}

impl RawPoint {
    fn point(self) -> RecordPoint {
        RecordPoint {
            event_record_id: self.id,
            timestamp: filetime_to_timestamp(self.filetime).unwrap_or(Timestamp::UNIX_EPOCH),
        }
    }
}

/// What a file being written says about its records.
struct FileStats {
    first: Option<RawPoint>,
    last: Option<RawPoint>,
    missing: Vec<MissingRange>,
    sources: SourceCounts,
    found_in: FoundIn,
    from_inputs: BTreeMap<u16, u64>,
}

impl FileStats {
    /// The stats of a file whose generation's last record before it is `previous`.
    fn after(previous: Option<RawPoint>) -> Self {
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
        let point = RawPoint {
            id: entry.id,
            filetime: entry.filetime,
        };
        if let Some(previous) = self.last
            && entry.id > previous.id + 1
        {
            self.missing
                .push(MissingRange::between(previous.point(), point.point()));
        }
        self.first.get_or_insert(point);
        self.last = Some(point);
        self.sources.add(entry.source);
        self.found_in.add(entry.flags);
        *self.from_inputs.entry(entry.input).or_default() += 1;
    }
}

/// A file being written, and the chunk being filled. The file is begun with its first chunk,
/// so that a generation with no record that can be written has no file.
struct FileInProgress<P> {
    file: Option<P>,
    /// Its name, once it is begun.
    name: String,
    chunks: u64,
    records: u64,
    /// The number of its generation, once the generation has a file.
    generation: Option<NonZeroU32>,
    /// The part of its generation that it holds.
    part: NonZeroU32,
    chunk: ChunkWriter,
    context: ChunkContext,
    stats: FileStats,
}

impl<P> FileInProgress<P> {
    /// Part `part` of the generation numbered `generation` (`None` until it has a file), after
    /// the part whose last record was `previous`.
    fn new(
        generation: Option<NonZeroU32>,
        part: NonZeroU32,
        previous: Option<RawPoint>,
        context_limit: usize,
    ) -> Self {
        FileInProgress {
            file: None,
            name: String::new(),
            chunks: 0,
            records: 0,
            generation,
            part,
            chunk: ChunkWriter::new(),
            context: ChunkContext::new(context_limit),
            stats: FileStats::after(previous),
        }
    }
}

/// Where a record is, for a message.
struct RecordAt<'e>(&'e Entry);

impl fmt::Display for RecordAt<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "record {} in chunk {}", self.0.id, self.0.chunk)
    }
}

/// What became of a record offered to the file being written, or of a chunk written into it.
#[derive(Debug, PartialEq, Eq)]
enum Offered {
    /// The record is in the chunk being filled, or lost (and counted); the chunk is written.
    Taken,
    /// The file is full: the record goes in the next part.
    FileFull,
}

/// Writes `chunk` into `file`, which is begun as `name()` if this is its first chunk.
fn write_chunk_bytes<S: Sink>(
    sink: &mut S,
    file: &mut Option<S::Pending>,
    chunk: &[u8],
    begin: impl FnOnce(&mut S) -> io::Result<S::Pending>,
) -> io::Result<()> {
    let out = match file {
        Some(out) => out,
        None => {
            let mut out = begin(sink)?;
            // The file header, once the chunks are known.
            out.write_all(&[0; EVTX_FILE_HEADER_SIZE])?;
            file.insert(out)
        }
    };
    out.write_all(chunk)
}

/// Writes the file header of `file`, of `chunks` chunks, and commits the file.
fn commit_file<S: Sink>(
    sink: &mut S,
    mut file: S::Pending,
    chunks: u64,
    next_record_id: u64,
) -> io::Result<()> {
    let header = file_header(chunks as usize, next_record_id, false);
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&header)?;
    sink.commit(file)
}

impl LogWriter<'_, '_> {
    /// Writes `entries` (of one generation, in the order of their IDs) into `file`, as many as
    /// fit in it. Returns how many of them it took: written, or lost.
    fn write_file<S: Sink>(
        &mut self,
        sink: &mut S,
        file: &mut FileInProgress<S::Pending>,
        entries: &[Entry],
    ) -> Result<usize, RebuildErrorKind> {
        let mut taken = entries.len();
        for (at, entry) in entries.iter().enumerate() {
            if self.offer(sink, file, entry)? == Offered::FileFull {
                taken = at;
                break;
            }
        }
        if !file.chunk.is_empty() {
            self.flush(sink, file)?;
        }
        Ok(taken)
    }

    /// Puts `entry` in the chunk being filled, writing the chunk when it is full. If that copy
    /// of the record can't be written, its next best copy is, if one can be: then that one
    /// is counted as written, and `entry` as a copy dropped.
    fn offer<S: Sink>(
        &mut self,
        sink: &mut S,
        file: &mut FileInProgress<S::Pending>,
        entry: &Entry,
    ) -> Result<Offered, RebuildErrorKind> {
        let (loss, why) = match self.offer_copy(sink, file, entry)? {
            CopyOffered::Done(offered) => return Ok(offered),
            CopyOffered::Failed(loss, why) => (loss, why),
        };
        let alternates = self.alternates.get(&entry.place()).cloned();
        for alternate in alternates.iter().flat_map(|copies| copies.iter()) {
            let copy = alternate.instead_of(entry);
            match self.offer_copy(sink, file, &copy)? {
                CopyOffered::Done(Offered::Taken) => {
                    log::info!(
                        "rebuild: {}: {why}; it is written from its copy in {}, chunk {}",
                        self.report.inputs[usize::from(entry.input)].label,
                        self.report.inputs[usize::from(copy.input)].label,
                        copy.chunk,
                    );
                    self.report.inputs[usize::from(copy.input)].uncount_duplicate();
                    self.report.inputs[usize::from(entry.input)].count(Fate::Duplicate, 1);
                    return Ok(Offered::Taken);
                }
                CopyOffered::Done(Offered::FileFull) => return Ok(Offered::FileFull),
                CopyOffered::Failed(..) => {}
            }
        }
        self.report.inputs[usize::from(entry.input)].lose(loss, Some(format_args!("{why}")));
        Ok(Offered::Taken)
    }

    /// Puts the copy of a record `entry` in the chunk being filled, writing the chunk when it
    /// is full; or says why that copy can't be written.
    fn offer_copy<S: Sink>(
        &mut self,
        sink: &mut S,
        file: &mut FileInProgress<S::Pending>,
        entry: &Entry,
    ) -> Result<CopyOffered, RebuildErrorKind> {
        let limit = self.limits.context;
        let at = RecordAt(entry);
        let input = usize::from(entry.input);
        // Again when the templates read take too much, or once a full chunk is written and
        // the templates read for it are let go of.
        'read: loop {
            let fresh = file.context.size() == 0;
            let chunk = self.cache.get(self.inputs, ChunkPlace::of(entry))?;
            let start = u64::from(entry.binxml_offset).wrapping_sub(EVTX_RECORD_HEADER_SIZE as u64);
            if let Some(loss) = chunk.left_out.at(start) {
                // The carve left the record out when it read the chunk again.
                return Ok(CopyOffered::Failed(
                    Loss::LoneRecord(loss),
                    format!("{at} was left out of its chunk when the carve read it again"),
                ));
            }
            if chunk.changed || !record_header_matches(&chunk.data, entry) {
                return Ok(CopyOffered::Failed(
                    Loss::NotRewritten,
                    format!("{at} changed in its input after it was first read"),
                ));
            }
            let read = read_record_body(&chunk.data, entry, &mut file.context);
            if file.context.is_over() {
                // What this record and the ones before it read takes too much: the chunk is
                // done, and the record is read again into the next.
                file.context = ChunkContext::new(limit);
                if fresh {
                    self.report.inputs[input].lose(
                        Loss::NotRewritten,
                        Some(format_args!("{at} takes too much to write")),
                    );
                    return Ok(CopyOffered::Done(Offered::Taken));
                }
                if !file.chunk.is_empty() && self.flush(sink, file)? == Offered::FileFull {
                    return Ok(CopyOffered::Done(Offered::FileFull));
                }
                continue;
            }
            let body = match read {
                Ok(body) => body,
                Err(err) => {
                    return Ok(CopyOffered::Failed(
                        Loss::NotRewritten,
                        format!("{at} can't be written again: {err}"),
                    ));
                }
            };
            let record = RecordToWrite {
                event_record_id: entry.id,
                filetime: entry.filetime,
                body: &body,
            };
            loop {
                match file.chunk.pack(&record, file.context.templates.as_slice()) {
                    Packed::In(_) => {
                        file.stats.add(entry);
                        return Ok(CopyOffered::Done(Offered::Taken));
                    }
                    Packed::TooLarge => {
                        self.report.inputs[input].lose(
                            Loss::TooLarge,
                            Some(format_args!(
                                "{at} does not fit in a chunk with its templates"
                            )),
                        );
                        file.context = ChunkContext::new(limit);
                        return Ok(CopyOffered::Done(Offered::Taken));
                    }
                    Packed::Full(full) => {
                        if self.write_chunk(sink, file, full)? == Offered::FileFull {
                            return Ok(CopyOffered::Done(Offered::FileFull));
                        }
                        // The record goes into the next chunk as it was read, unless the
                        // templates read for the chunks before take too much.
                        if file.context.is_worn() {
                            file.context = ChunkContext::new(limit);
                            continue 'read;
                        }
                    }
                }
            }
        }
    }

    /// Writes the chunk being filled into the file.
    fn flush<S: Sink>(
        &mut self,
        sink: &mut S,
        file: &mut FileInProgress<S::Pending>,
    ) -> Result<Offered, RebuildErrorKind> {
        let full = std::mem::replace(&mut file.chunk, ChunkWriter::new());
        self.write_chunk(sink, file, full)
    }

    /// Writes `chunk` into the file, with its records numbered on from the last one's. The log
    /// gets its base and the generation its number when the file is begun: only a log and a
    /// generation with a file have them.
    fn write_chunk<S: Sink>(
        &mut self,
        sink: &mut S,
        file: &mut FileInProgress<S::Pending>,
        chunk: ChunkWriter,
    ) -> Result<Offered, RebuildErrorKind> {
        let first_number = file.records + 1;
        file.records += chunk.records();
        let bytes = chunk.finish_numbered(first_number);
        let (names, naming) = (&mut self.names, &mut self.naming);
        let log = self.report.logs.last().and_then(|log| log.name.as_ref());
        let (name, generation, part) = (&mut file.name, &mut file.generation, file.part);
        let written = write_chunk_bytes(sink, &mut file.file, &bytes, |sink| {
            let generation = *generation.get_or_insert_with(|| {
                naming.generations += 1;
                generation_number(naming.generations as usize - 1)
            });
            let base = naming.base.get_or_insert_with(|| names.base(log));
            // A name that the file system takes to be one of a file written already is given
            // up for the next.
            loop {
                *name = names.file(base, generation, part);
                match sink.begin(name) {
                    Err(err) if is_written_already(&err) => {
                        log::warn!("rebuild: {err}: the file gets another name");
                    }
                    begun => return begun,
                }
            }
        });
        written.map_err(|source| RebuildErrorKind::Write {
            path: sink.path(&file.name),
            source,
        })?;
        file.chunks += 1;
        Ok(if file.chunks == self.limits.chunks {
            Offered::FileFull
        } else {
            Offered::Taken
        })
    }

    /// Writes the file header, commits the file, and adds it to the report. Its records are
    /// counted as written once it is committed.
    fn finish_file<S: Sink>(
        &mut self,
        sink: &mut S,
        file: FileInProgress<S::Pending>,
    ) -> Result<(), RebuildErrorKind> {
        let FileInProgress {
            file: out,
            name,
            chunks,
            records,
            generation,
            part,
            stats,
            ..
        } = file;
        // A file that holds nothing is a valid log, but says nothing: none is written.
        let (Some(out), Some(generation), Some(first), Some(last)) =
            (out, generation, stats.first, stats.last)
        else {
            return Ok(());
        };
        commit_file(sink, out, chunks, last.id.saturating_add(1)).map_err(|source| {
            RebuildErrorKind::Write {
                path: sink.path(&name),
                source,
            }
        })?;
        for (&input, &records) in &stats.from_inputs {
            self.report.inputs[usize::from(input)].count(Fate::Written, records);
        }
        let Some(log) = self.report.logs.last_mut() else {
            return Ok(());
        };
        log.generations = log.generations.max(generation.get());
        log.files.push(RebuiltFile {
            file_name: name,
            generation,
            part,
            records,
            chunks,
            first: first.point(),
            last: last.point(),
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
    use crate::rewrite::Template;
    use std::rc::Rc;

    fn security_log() -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("samples/security.evtx");
        std::fs::read(path).unwrap()
    }

    fn input_of(log: &[u8]) -> Input<'_> {
        Input::Evtx(EvtxInput::from_reader("log", Cursor::new(log)))
    }

    #[cfg(feature = "multithreading")]
    #[test]
    fn a_rebuild_uses_as_many_threads_as_there_are_cpus_by_default() {
        let cpus = rayon::current_num_threads();
        assert_eq!(Rebuild::new().settings.get_num_threads(), cpus);
        assert_eq!(Rebuild::new().threads(0).settings.get_num_threads(), cpus);
        assert_eq!(Rebuild::new().threads(3).settings.get_num_threads(), 3);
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
            index.report.inputs = vec![inputs[0].report()];
            let seeds = index_inputs(&mut inputs, ParserSettings::new(), 0, false, &mut index);
            index.entries.retain(|entry| !gone.contains(&entry.id));
            dedup_copies(&mut index, false);
            assign_generations(&mut index);
            let limits = Limits {
                chunks: 2,
                ..LIMITS
            };
            write_logs(
                &mut inputs,
                &mut index,
                seeds,
                &mut MemorySink::default(),
                limits,
            )
            .unwrap();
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
        assert_eq!(gap.count, 50);
        assert_eq!((gap.previous, gap.next), (parts[0].last, parts[1].first));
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
            .evtx(EvtxInput::from_reader("log", Cursor::new(&log)))
            .run(&mut sink, LIMITS)
            .unwrap_err();
        assert!(matches!(failure.kind, RebuildErrorKind::Write { .. }));
        assert_eq!(failure.report.files().count(), 0);
        assert_eq!(sink.begun, 1);
        assert_eq!(sink.dropped.get(), 1);
    }

    #[test]
    fn a_rebuild_that_stops_counts_what_it_found_and_is_incomplete() {
        let log = security_log();
        let failure = Rebuild::new()
            .evtx(EvtxInput::from_reader("log", Cursor::new(&log)))
            .run(&mut FailingSink::default(), LIMITS)
            .unwrap_err();
        let input = &failure.report.inputs[0];
        assert!(input.records > 0, "{input:?}");
        assert_eq!(input.not_processed, input.records, "{input:?}");
        assert_eq!(
            input.records,
            input.written + input.duplicates + input.losses.total() + input.not_processed
        );
        assert!(failure.report.is_incomplete());
        let json = serde_json::to_value(failure.report.to_json(Some(&failure))).unwrap();
        assert_eq!(json["incomplete"], true, "{json}");
    }

    /// A source whose byte `flip.0` changes on the read that covers it after `flip.1` more.
    struct Flipping {
        data: Vec<u8>,
        pos: u64,
        flip: Rc<std::cell::Cell<Option<(usize, u32)>>>,
    }

    impl Read for Flipping {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let at = (self.pos as usize).min(self.data.len());
            let n = buf.len().min(self.data.len() - at);
            if let Some((byte, after)) = self.flip.get()
                && (at..at + n).contains(&byte)
            {
                if after == 0 {
                    self.data[byte] ^= 0xff;
                    self.flip.set(None);
                } else {
                    self.flip.set(Some((byte, after - 1)));
                }
            }
            buf[..n].copy_from_slice(&self.data[at..at + n]);
            self.pos += n as u64;
            Ok(n)
        }
    }

    impl Seek for Flipping {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.pos = match pos {
                SeekFrom::Start(at) => at,
                SeekFrom::End(delta) => self.data.len() as u64 + delta as u64,
                SeekFrom::Current(delta) => self.pos.wrapping_add(delta as u64),
            };
            Ok(self.pos)
        }
    }

    #[test]
    fn a_lone_record_is_checked_when_its_chunk_is_read_again() {
        // The second chunk of the log lost its header: its records are lone records. One of
        // them changes in the source after the first read. A chunk of lone records kept from
        // the first read is written as it was read; one read again leaves the record out.
        let log = security_log();
        let mut image = log[EVTX_FILE_HEADER_SIZE..][..2 * EVTX_CHUNK_SIZE].to_vec();
        image[EVTX_CHUNK_SIZE..][..512].fill(0);
        for (max_seeds, changed) in [(CHUNK_CACHE, 0), (0, 1)] {
            let flip = Rc::new(std::cell::Cell::new(None));
            let source = Flipping {
                data: image.clone(),
                pos: 0,
                flip: flip.clone(),
            };
            let mut carved = CarvedEvtx::new(source).unwrap();
            let record = carved.lone_records()[3].clone();
            let end = record.offset as usize + record.size as usize;
            // The first read reads the byte twice.
            flip.set(Some((end - 6, 2)));
            let limits = Limits {
                seeds: max_seeds,
                ..LIMITS
            };
            let report = Rebuild::new()
                .threads(1)
                .carve(CarveInput::new("image", &mut carved))
                .run(&mut MemorySink::default(), limits)
                .unwrap();
            let input = &report.inputs[0];
            assert_eq!(input.losses.lone_records.changed, changed, "{input:?}");
            assert_eq!(input.losses.total(), changed, "{input:?}");
            assert_eq!(input.written + input.duplicates, input.records - changed);
            // Read again only when it was not kept.
            assert_eq!(flip.get().is_none(), changed == 1, "{flip:?}");
        }
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn publisher(out: &OutputDir) -> Publisher<'_> {
        Publisher::new(out, &[]).unwrap()
    }

    #[test]
    fn a_staged_file_that_fails_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = publisher(&out);
        let mut file = publisher.begin("a.evtx").unwrap();
        // The file is written under another name.
        assert_eq!(names_in(dir.path()).len(), 1);
        assert!(!dir.path().join("a.evtx").exists());
        file.write_all(b"half").unwrap();
        drop(file);
        assert!(names_in(dir.path()).is_empty());
    }

    #[test]
    fn a_staged_file_is_not_begun_over_an_existing_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.evtx"), b"theirs").unwrap();
        let out = OutputDir::new(dir.path());
        let mut publisher = publisher(&out);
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
    fn a_file_put_in_place_while_a_staged_file_is_written_is_not_replaced() {
        // Put there before the check, or between the check and the publishing; empty, as a
        // reservation was, or not.
        for (just_before, theirs) in [(false, &b"theirs"[..]), (true, b"theirs"), (true, b"")] {
            let dir = tempfile::tempdir().unwrap();
            let out = OutputDir::new(dir.path());
            let mut publisher = publisher(&out);
            let mut file = publisher.begin("a.evtx").unwrap();
            file.write_all(b"new").unwrap();
            let target = dir.path().join("a.evtx");
            if just_before {
                publisher.before_publish = Some(Box::new(move |target: &Path| {
                    std::fs::write(target, theirs).unwrap()
                }));
            } else {
                std::fs::write(&target, theirs).unwrap();
            }
            let err = publisher.commit(file).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
            assert_eq!(std::fs::read(&target).unwrap(), theirs);
            // Its staged copy is gone.
            assert_eq!(names_in(dir.path()), ["a.evtx"]);
        }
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
        let mut publisher = publisher(&out);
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

    #[cfg(unix)]
    #[test]
    fn a_protected_file_that_cant_be_found_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // A link to itself: whether a file is there can't be told.
        let input = dir.path().join("loop.evtx");
        std::os::unix::fs::symlink(&input, &input).unwrap();
        let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
        let (path, _) = Publisher::new(&out, &[&input]).err().unwrap();
        assert_eq!(path, input);
        // One that is not there can't be replaced.
        let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
        assert!(Publisher::new(&out, &[&dir.path().join("none.evtx")]).is_ok());
        // Without replacing, none needs to be found.
        assert!(Publisher::new(&OutputDir::new(dir.path()), &[&input]).is_ok());
    }

    #[test]
    fn a_file_written_is_not_replaced_by_a_later_file_of_the_run() {
        for on_existing in [OnExisting::Fail, OnExisting::Replace] {
            let dir = tempfile::tempdir().unwrap();
            let out = OutputDir::new(dir.path()).on_existing(on_existing);
            let mut publisher = publisher(&out);
            // A file system that takes `A.evtx` and `a.evtx` to be one name.
            publisher.name_on_disk = Some(|name| name.to_lowercase());
            let mut file = publisher.begin("a.evtx").unwrap();
            file.write_all(b"first").unwrap();
            publisher.commit(file).unwrap();
            let err = publisher.begin("A.evtx").err().unwrap();
            assert!(is_written_already(&err), "{err}");
            // Nor when the name is made one while the file is written.
            publisher.name_on_disk = None;
            let mut file = publisher.begin("b.evtx").unwrap();
            file.target = dir.path().join("a.evtx");
            file.write_all(b"second").unwrap();
            let err = publisher.commit(file).unwrap_err();
            assert!(is_written_already(&err), "{err}");
            assert_eq!(std::fs::read(dir.path().join("a.evtx")).unwrap(), b"first");
            assert_eq!(names_in(dir.path()), ["a.evtx"]);
        }
    }

    #[test]
    fn a_log_whose_name_the_file_system_takes_for_another_logs_gets_another_name() {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
        let mut publisher = publisher(&out);
        // A file system that takes every log's name to be the first's.
        publisher.name_on_disk = Some(|name| match name.split_once('~') {
            Some((_, rest)) => format!("other~{rest}"),
            None => "same.evtx".to_string(),
        });
        let inputs = ["samples/security.evtx", "samples/system.evtx"];
        let report = Rebuild::new()
            .evtx(EvtxInput::from_path(inputs[0]))
            .evtx(EvtxInput::from_path(inputs[1]))
            .run(&mut publisher, LIMITS)
            .unwrap();
        let files: Vec<&str> = report.files().map(|file| file.file_name.as_str()).collect();
        assert!(files.len() > 1, "{files:?}");
        assert_eq!(
            files.iter().filter(|name| name.contains('~')).count(),
            files.len() - 1
        );
        // Each is there, whole.
        assert_eq!(names_in(dir.path()).len(), files.len());
        for name in names_in(dir.path()) {
            let mut parser = crate::EvtxParser::from_path(dir.path().join(name)).unwrap();
            assert!(parser.records().all(|record| record.is_ok()));
        }
    }

    #[test]
    fn a_chunk_context_counts_the_bytes_that_its_templates_hold() {
        let mut context = ChunkContext::new(50_000);
        assert_eq!(context.size(), 0);
        context.templates.add(Template {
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
