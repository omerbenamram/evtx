//! Carves EVTX chunks and records out of raw data: a disk image, unallocated space, a memory
//! dump, or a damaged log whose file header is gone.
//!
//! [`CarvedEvtx`] scans a source once and presents what it found as a virtual EVTX file, which
//! implements [`Read`] and [`Seek`]. Pass it to [`EvtxParser`] and every parser setting and
//! output format works on carved data, including the recovery of stale records from slack
//! (`ParserSettings::recover_records`). To write the carved records back out as EVTX files, one
//! set for each log, see [`crate::rebuild`].
//!
//! # The virtual file
//!
//! The virtual file consists of a file header written by the carve, then each carved chunk in
//! the order of [`CarvedEvtx::chunk_offsets`], then the chunks that contain lone records. The
//! parser starts at the chunk with the lowest record ID and wraps around, as it does for any
//! log.
//!
//! - A chunk is carved where the source contains `ElfChnk\0` followed by a plausible chunk
//!   header. Two chunks are copies when their header and records, up to the chunk's free
//!   space, are the same (the same log in a volume shadow copy or a backup). Of two copies, the
//!   one with more bytes in the source is kept, at the place of the first one found.
//! - A chunk of a log that NTFS compressed is decoded from its LZNT1 data (see
//!   [Logs that NTFS compressed](#logs-that-ntfs-compressed)).
//! - A chunk whose file is fragmented is reassembled from its pieces when the bytes prove the
//!   join (see [Chunks split across fragments](#chunks-split-across-fragments)).
//! - [`CarvedEvtx::chunk_origins`] yields where each chunk of the virtual file came from.
//! - A byte of the source that cannot be read reads as zero in the virtual file.
//!   [`CarvedEvtx::unreadable_bytes`] counts them.
//!
//! # Lone records
//!
//! A lone record is a record outside every carved chunk: its chunk header was overwritten, or
//! is in a cluster that is lost. With [`Scan::LoneRecords`] or
//! [`Scan::LoneRecordsAndManifests`] (the default), the scan finds them, finds the template that
//! each one uses, and writes them into chunks of their own. [`CarvedEvtx::lone_records`] lists
//! them, with where each of their templates came from ([`LoneTemplate`]).
//!
//! A record's template is defined in its chunk, so a lone record's template is looked for in its
//! own bytes, in the bytes of its lost chunk, then by GUID or by template ID and value types in
//! the carved chunks, the other lone records, the WEVT cache ([`CarveOptions::wevt_cache`]) and
//! the template manifests in the source. When none of these has it, the record comes out with a
//! [synthetic template](LoneTemplate::Synthetic) built from its values, which keeps its record
//! ID, timestamp and values but not the names of its elements.
//!
//! A lone record that cannot be written into a chunk so that it renders as it was found is left
//! out, logged as a warning, and counted in [`CarvedEvtx::lone_record_losses`]. Lone records are
//! read from the source again each time the parser reads their chunk, so a source that changes
//! after the scan can lose more of them then.
//!
//! # Template manifests
//!
//! Windows keeps the templates of each event provider in the `WEVT_TEMPLATE` resource of the
//! provider's DLL or EXE: a template manifest, which starts with `CRIM`. A disk image that
//! contains event logs often contains those binaries too. With
//! [`Scan::LoneRecordsAndManifests`], the scan also finds manifests in the source, and lone
//! records take templates from them. [`CarvedEvtx::template_manifests`] lists them, and
//! [`TemplateOrigin::Manifest`] marks a template that came from one. A manifest that NTFS or WOF
//! compressed is not found.
//!
//! # Logs that NTFS compressed
//!
//! Windows often keeps `winevt\Logs` compressed. Each chunk of a compressed log starts a new
//! LZNT1 sub-block, so its magic is still in the source uncompressed. The carve decodes the
//! chunk from there, trying each cluster size from 512 bytes to 4 KiB until the chunk's events
//! CRC32 matches, and then treats it as any other chunk. [`NtfsCompression::cluster_size`]
//! contains the cluster size, or `None` when the chunk does not show it.
//!
//! Not handled:
//!
//! - A chunk whose events CRC32 matches with no cluster size keeps the part up to its last
//!   whole record, without its slack.
//! - A log whose file header is not where an EVTX file has it.
//! - A chunk whose first 4 KiB NTFS stored uncompressed, with the rest of its unit: it is carved
//!   as an uncompressed chunk, and its bytes after the first unit are not its own.
//! - Lone records inside compressed data are not found.
//!
//! The decoding is bounded: all chunks together decode to at most 64 MiB plus 32 bytes for each
//! byte of the source scanned so far. Past that, a chunk keeps only its first 4 KiB.
//!
//! # Chunks split across fragments
//!
//! A log on a volume is often fragmented, and a chunk can start in one run of clusters and go on
//! in another. The scan carves such a chunk up to the break, then looks for its rest by the
//! record that follows the break: among the lone records for an uncompressed chunk, among the
//! starts of compression units for a compressed one, and at the next chunk of the log. A chunk
//! reassembled this way is kept only when its events CRC32 matches the reassembled bytes, or,
//! for a chunk whose flags say that it has no CRC32, when its record IDs count up by one from
//! record to record. Otherwise the cut chunk is carved up to the break.
//!
//! [`CarvedChunk::extents`] contains more than one range for a reassembled chunk. Such a chunk
//! keeps its records up to its free space, without its slack, and its cut copies and the lone
//! records in its pieces are dropped.
//!
//! [`EvtxParser`]: crate::EvtxParser
//!
//! # Example
//!
//! ```no_run
//! use evtx::EvtxParser;
//! use evtx::carve::{CarvedEvtx, ChunkOrigin};
//! use std::fs::File;
//!
//! let carved = CarvedEvtx::new(File::open("unallocated.bin")?)?;
//! for (n, origin) in carved.chunk_origins().enumerate() {
//!     match origin {
//!         ChunkOrigin::Carved(chunk) if chunk.compression.is_some() => {
//!             eprintln!("chunk {n}: decoded from LZNT1 data at offset {}", chunk.offset)
//!         }
//!         ChunkOrigin::Carved(chunk) => eprintln!("chunk {n}: at offset {}", chunk.offset),
//!         ChunkOrigin::LoneRecords => eprintln!("chunk {n}: lone records"),
//!         _ => {}
//!     }
//! }
//! for record in carved.lone_records() {
//!     eprintln!(
//!         "record {} was found alone at offset {}: template {}",
//!         record.event_record_id, record.offset, record.template
//!     );
//! }
//! let mut parser = EvtxParser::from_read_seek(carved)?;
//! for record in parser.records_json() {
//!     println!("{}", record?.data);
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::Arc;

use self::compressed::Layout;
use self::lznt1::{Clusters, SUB_BLOCK_SIZE};
use self::stored::Stored;
use self::workers::{Candidate, DecodedAhead, Workers};
use crate::checksum_ieee;
use crate::err::{ChunkError, EvtxError};
use crate::evtx_chunk::{
    EVTX_CHUNK_HEADER_SIZE, EvtxChunkData, EvtxChunkHeader, Verdict, chunk_header_crc, verdict,
    verdict_after_crc,
};
use crate::evtx_parser::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE};
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC};
use crate::utils::bytes;
#[cfg(feature = "wevt_templates")]
use crate::wevt_templates::WevtCache;

mod compressed;
mod fragments;
mod lone;
mod lznt1;
pub(crate) mod manifests;
mod stored;
mod workers;

use lone::LeftOut;
pub(crate) use lone::LoneLoss;
pub use lone::{
    DefinitionSite, LoneRecord, LoneRecordLosses, LoneTemplate, MatchedBy, TemplateOrigin,
};
use lone::{FoundRecord, LoneSearch};
pub use manifests::CarvedManifest;

const CHUNK_MAGIC: &[u8; 8] = b"ElfChnk\0";
/// Enough of a candidate to tell whether it is a chunk (see [`looks_like_a_chunk`]): its
/// header, and the magic of the record after it.
const CHUNK_HEAD_SIZE: usize = EVTX_CHUNK_HEADER_SIZE + EVTX_RECORD_MAGIC.len();
/// A sector: clusters, and so the fragments of a file and NTFS compression units, start at one.
const SECTOR: usize = 512;
/// How much of the source is searched at once.
const SCAN_BLOCK_SIZE: usize = 8 << 20;
/// How much is given up around a byte that can't be read: a page, which is what a read of a
/// bad sector through the page cache loses.
const UNREADABLE_STEP: u64 = 4096;
/// After this many bytes in a row of which none can be read, the rest of the source is taken to
/// be unreadable too.
const GIVE_UP_AFTER: u64 = 1 << 30;
/// How many bytes chunks found in NTFS-compressed data may decode to in all, at first and then
/// for each byte of the source searched. A chunk whose events CRC32 does not match is decoded
/// in each of the ways its compression units can be laid out (up to 30, of up to 64 KiB), and a
/// crafted source could have one every few hundred bytes. This keeps the work linear in the
/// size of the source; a volume of compressed logs decodes to about 2 bytes for each of its own.
const DECODE_BUDGET: u64 = 64 << 20;
const DECODE_BUDGET_PER_BYTE: u64 = 32;

/// The chunks carved from a source, read as a virtual EVTX file (see the [module docs](self)).
///
/// Each chunk is read from the source when the parser asks for it, so the source is held open,
/// not copied. A chunk of which the source contains only part, because the source ends or the
/// next chunk carved starts within its 64 KiB, reads as zeros from the first of its records
/// that the source does not contain whole.
///
/// Where the source cannot be read (a bad sector), the scan goes on past it, and
/// [`unreadable_bytes`](Self::unreadable_bytes) returns how much was skipped. A chunk with such
/// a hole in it ends there, like a chunk of which the source contains only part.
///
/// A chunk of a log that NTFS compressed is decoded from the source when the parser reads it
/// (see the [module docs](self#logs-that-ntfs-compressed)), and the last one decoded is kept.
/// A read of its first 4 KiB, which contain its header, decodes only those.
#[derive(Debug)]
pub struct CarvedEvtx<R> {
    source: R,
    offsets: Vec<u64>,
    chunks: Vec<Carved>,
    /// The last compressed chunk decoded whole, and the first 4 KiB of the last one decoded in
    /// part, by number: the parser reads a chunk in parts, and the header of each chunk first.
    decoded: Decompressed,
    head: Decompressed,
    /// The source bytes of the last compressed chunk decoded.
    input: Vec<u8>,
    /// The chunks for the lone records, after the carved ones.
    lone: lone::LoneChunks,
    /// The last of them written, and its number among them.
    lone_chunk: Option<(usize, Vec<u8>)>,
    /// The template manifests found in the source.
    manifests: Vec<CarvedManifest>,
    source_len: u64,
    header: Vec<u8>,
    position: u64,
    unreadable: u64,
}

/// A compressed chunk decoded, by number.
#[derive(Debug, Default)]
struct Decompressed {
    index: Option<usize>,
    bytes: Vec<u8>,
}

/// A chunk that was carved: where its bytes are, and how many of them it holds.
#[derive(Debug, Clone)]
struct Carved {
    /// The rest reads as zeros.
    held: usize,
    stored: Stored,
    /// For a chunk put together from more than one piece, what proves the join.
    joined_by: Option<JoinedBy>,
}

/// Where a chunk of the virtual file came from: see [`CarvedEvtx::chunk_origins`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChunkOrigin<'a> {
    /// A chunk carved from the source.
    Carved(CarvedChunk<'a>),
    /// A chunk that the carve wrote to contain lone records (see
    /// [`CarvedEvtx::lone_records`]).
    LoneRecords,
}

/// A chunk carved from the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CarvedChunk<'a> {
    /// The source offset of the chunk's magic, or of the LZNT1 sub-block that contains it for a
    /// compressed chunk. This is the offset in [`CarvedEvtx::chunk_offsets`].
    pub offset: u64,
    /// The source ranges that contain the chunk's bytes (its LZNT1 data, for a compressed
    /// chunk), in order: one range, or one for each piece of a chunk reassembled from a
    /// fragmented file (see [Chunks split across fragments](crate::carve#chunks-split-across-fragments)).
    pub extents: &'a [Range<u64>],
    /// How the chunk was compressed, or `None` for a chunk stored uncompressed in the source.
    pub compression: Option<NtfsCompression>,
    /// For a chunk reassembled from more than one piece, what proves that the pieces belong
    /// together. `None` for a chunk in one piece.
    pub joined_by: Option<JoinedBy>,
}

/// What proves that the pieces of a reassembled chunk belong together (see [Chunks split
/// across fragments](crate::carve#chunks-split-across-fragments)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum JoinedBy {
    /// The chunk's events CRC32 matches its records.
    Crc32,
    /// The chunk is flagged as having no CRC32, and its records follow each other to its free
    /// space with record IDs one apart. This is weaker: two pieces can fit the records' IDs
    /// and sizes with other values. Such a join is made only when no piece with other bytes
    /// fits as well.
    RecordChain,
}

impl CarvedChunk<'_> {
    /// Returns `true` if the chunk was reassembled from more than one piece of the source.
    pub fn is_reassembled(&self) -> bool {
        self.extents.len() > 1
    }
}

/// How a carved chunk was compressed (see
/// [Logs that NTFS compressed](crate::carve#logs-that-ntfs-compressed)).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct NtfsCompression {
    /// The number of bytes of LZNT1 data that the decoded part of the chunk takes, counted along
    /// [`CarvedChunk::extents`]. The extents can contain a few bytes more: the header of the
    /// sub-block after the last one decoded, which shows where that one ends.
    pub compressed_len: u64,
    /// The cluster size of the volume, in bytes: 512, 1024, 2048 or 4096. `None` when the
    /// chunk does not show it. Then only the part that decodes the same with every possible
    /// cluster size is read (its first 4, 12 or 28 KiB), and the rest of the chunk reads as
    /// zeros. That happens when the chunk's records end early in its first compression unit,
    /// when none of its records past its first 4 KiB is whole with any cluster size, or when the
    /// carve's decoding budget ran out before this chunk.
    pub cluster_size: Option<u32>,
}

/// What [`CarvedEvtx::with_options`] scans the source for. Chunks are always carved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Scan {
    /// Chunks only.
    ChunksOnly,
    /// Chunks and lone records, with templates from the carved chunks, the other lone records
    /// and the WEVT cache.
    LoneRecords,
    /// Chunks and lone records, and the template manifests in the source as a further place
    /// to find lone records' templates (see
    /// [Template manifests](crate::carve#template-manifests)).
    #[default]
    LoneRecordsAndManifests,
}

/// Options for [`CarvedEvtx::with_options`]. The default scans for chunks, lone records and
/// template manifests, without a WEVT cache.
///
/// # Example
///
/// ```no_run
/// use evtx::carve::{CarveOptions, CarvedEvtx, Scan};
/// use std::fs::File;
///
/// let options = CarveOptions::new().scan(Scan::ChunksOnly);
/// let carved = CarvedEvtx::with_options(File::open("unallocated.bin")?, options)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Default)]
pub struct CarveOptions {
    scan: Scan,
    threads: usize,
    #[cfg(feature = "wevt_templates")]
    wevt_cache: Option<Arc<WevtCache>>,
}

impl CarveOptions {
    /// Creates the default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets what to scan the source for. The default is [`Scan::LoneRecordsAndManifests`].
    pub fn scan(mut self, scan: Scan) -> Self {
        self.scan = scan;
        self
    }

    /// Sets how many threads the scan uses: `0` (the default) for one for each CPU, as
    /// [`ParserSettings::num_threads`](crate::ParserSettings::num_threads) does. The source is
    /// read and searched on the calling thread whatever the count, and what the carve finds is
    /// the same with any count: the workers decode the chunks in NTFS-compressed data ahead of
    /// the scan, which is most of the time that a carve of a compressed volume takes. With more
    /// than one, the carve starts its own pool of that many threads, and holds more memory: the
    /// chunks decoded ahead (up to 16 for each thread and 256 in all, of 64 KiB each: 16 MiB at
    /// most), and the offsets of the chunk magics of the 8 MiB block being scanned (8 bytes
    /// each). With `1`, the scan runs on the calling thread, and the search for lone records on
    /// one thread more, as before. Without the `multithreading` feature, the scan always runs
    /// on the calling thread.
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = threads;
        self
    }

    /// Sets a WEVT cache in which to look for the templates of lone records, after the carved
    /// chunks and the other lone records, and before the template manifests in the source.
    /// Only [`CarvedEvtx::with_options`] uses it, and only for lone records: to render the
    /// records of carved chunks with it, pass it to the parser too
    /// (`ParserSettings::wevt_cache`).
    #[cfg(feature = "wevt_templates")]
    pub fn wevt_cache(mut self, cache: Arc<WevtCache>) -> Self {
        self.wevt_cache = Some(cache);
        self
    }

    /// How many threads the scan uses.
    fn thread_count(&self) -> usize {
        crate::evtx_parser::threads_for(self.threads)
    }
}

/// A chunk of the virtual file, read whole (see [`CarvedEvtx::read_chunk`]).
pub(crate) struct ChunkRead {
    number: u64,
    /// Its 64 KiB.
    bytes: Vec<u8>,
    /// Whether the carve wrote it to hold lone records.
    lone: bool,
    left_out: LeftOutRecords,
}

impl ChunkRead {
    /// The chunk's bytes, and the lone records left out of it.
    pub(crate) fn into_parts(self) -> (Vec<u8>, LeftOutRecords) {
        (self.bytes, self.left_out)
    }

    /// The chunk's bytes.
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Whether the carve wrote the chunk to hold lone records.
    pub(crate) fn is_lone(&self) -> bool {
        self.lone
    }

    /// The lone records left out of the chunk.
    pub(crate) fn left_out(&self) -> &LeftOutRecords {
        &self.left_out
    }

    /// Parses the chunk as the parser parses a chunk of a file: `None` for a chunk of zeros.
    /// With `validate_checksums`, a chunk whose CRC32s do not match is an error. The CRC32s of
    /// a chunk of lone records are the carve's, of what it holds, so they always match.
    pub(crate) fn parse(
        self,
        validate_checksums: bool,
    ) -> (crate::err::Result<Option<EvtxChunkData>>, LeftOutRecords) {
        let chunk =
            crate::evtx_parser::chunk_from_bytes(self.bytes, self.number, validate_checksums);
        (chunk, self.left_out)
    }
}

/// The lone records left out of a chunk of lone records when it was written. Their bytes in
/// the chunk are zeros, but for the names and template definitions that the records after them
/// use, so the parser fails to read a record there.
#[derive(Debug, Clone, Default)]
pub(crate) struct LeftOutRecords(Vec<LeftOut>);

impl LeftOutRecords {
    /// Why the record that would start at `offset` in the chunk was left out, if it was.
    pub(crate) fn at(&self, offset: u64) -> Option<LoneLoss> {
        self.0
            .iter()
            .find(|left_out| u64::from(left_out.offset) == offset)
            .map(|left_out| left_out.loss)
    }

    /// Whether `err`, from the parser, is the failure to read a record that was left out. The
    /// carve counts that record ([`CarvedEvtx::lone_record_losses`]).
    pub(crate) fn explains(&self, err: &EvtxError) -> bool {
        matches!(err, EvtxError::FailedToReadRecordAt { offset, .. } if self.at(*offset).is_some())
    }

    /// Why each record was left out.
    pub(crate) fn losses(&self) -> impl Iterator<Item = LoneLoss> + '_ {
        self.0.iter().map(|left_out| left_out.loss)
    }

    /// Whether no record was left out.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<R: Read + Seek> CarvedEvtx<R> {
    /// Scans all of `source` with the default [`CarveOptions`]: for chunks, lone records and
    /// template manifests.
    ///
    /// # Errors
    ///
    /// Fails only when nothing of the source can be read. Bytes that cannot be read are
    /// skipped and counted in [`unreadable_bytes`](Self::unreadable_bytes).
    pub fn new(source: R) -> io::Result<Self> {
        Self::with_options(source, CarveOptions::default())
    }

    /// Scans all of `source` with `options`.
    ///
    /// # Errors
    ///
    /// Fails as [`new`](Self::new) does.
    pub fn with_options(mut source: R, options: CarveOptions) -> io::Result<Self> {
        let source_len = source.seek(SeekFrom::End(0))?;
        let workers = Workers::new(options.thread_count());
        let scan = |source: &mut R, lone: Option<&mut LoneSearch<'_, '_>>| {
            find_chunks(source, source_len, lone, &workers)
        };
        let manifests = options.scan == Scan::LoneRecordsAndManifests;
        let ((mut found, after), lone_found) = if options.scan == Scan::ChunksOnly {
            (scan(&mut source, None)?, lone::LoneFound::default())
        } else if cfg!(feature = "multithreading") {
            std::thread::scope(|threads| {
                let mut lone = LoneSearch::new(Some(threads), manifests);
                let found = scan(&mut source, Some(&mut lone))?;
                io::Result::Ok((found, lone.finish()))
            })?
        } else {
            let mut lone = LoneSearch::new(None, manifests);
            let found = scan(&mut source, Some(&mut lone))?;
            (found, lone.finish())
        };
        // The chunks that the scan found cut short where their file is fragmented, put
        // together where the source proves how.
        let joined = fragments::reassemble(
            &mut source,
            source_len,
            &mut found,
            after,
            &lone_found.records,
        );
        if joined.joined > 0 || joined.copies > 0 {
            log::info!(
                "carving: {} chunks put together from pieces of the source, {} cut chunks \
                 dropped as copies of another",
                joined.joined,
                joined.copies
            );
        }
        let lone_records = found.without_owned(lone_found.records);
        let unreadable = found.unreadable();
        let next_record_id = found.next_record_id;
        let (chunks, mut carved) = found.finish();
        let manifests = lone_found.manifests.finish(&mut source, source_len);
        // In the order of their starts: a copy of a chunk that holds more of it takes the
        // place of the first one found.
        carved.sort_by_key(|chunk| chunk.carved.stored.offset());
        let sources = lone::Sources {
            carved: &carved,
            #[cfg(feature = "wevt_templates")]
            wevt_cache: options.wevt_cache.as_deref(),
            manifests: &manifests.templates,
        };
        let lone = lone::build(&mut source, source_len, lone_records, &sources);
        let next_record_id = lone
            .records
            .iter()
            .map(|record| record.event_record_id.saturating_add(1))
            .fold(next_record_id, u64::max);
        let header = crate::rewrite::file_header(chunks.len() + lone.len(), next_record_id, true);
        Ok(CarvedEvtx {
            source,
            offsets: chunks.iter().map(|chunk| chunk.stored.offset()).collect(),
            chunks,
            decoded: Decompressed::default(),
            head: Decompressed::default(),
            input: Vec::new(),
            lone,
            lone_chunk: None,
            manifests: manifests.manifests,
            source_len,
            header,
            position: 0,
            unreadable,
        })
    }

    /// Returns the records found outside every carved chunk, in the order found, with where
    /// each one's templates came from. The virtual file contains them in chunks of their own,
    /// after the carved chunks (see [Lone records](self#lone-records)).
    pub fn lone_records(&self) -> &[LoneRecord] {
        &self.lone.records
    }

    /// Returns the template manifests found in the source, in order. Empty unless the scan was
    /// [`Scan::LoneRecordsAndManifests`].
    ///
    /// ```no_run
    /// use evtx::carve::CarvedEvtx;
    /// use std::fs::File;
    ///
    /// let carved = CarvedEvtx::new(File::open("disk.img")?)?;
    /// for manifest in carved.template_manifests() {
    ///     eprintln!(
    ///         "a manifest at offset {} lists {} templates",
    ///         manifest.offset, manifest.template_count
    ///     );
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn template_manifests(&self) -> &[CarvedManifest] {
        &self.manifests
    }

    /// Returns counts of the lone records that were found but that the virtual file does not
    /// contain, by reason.
    ///
    /// Records too large for a chunk, and records that could not be read when the chunks were
    /// planned, are known after the scan. A chunk of lone records is written from the source
    /// each time it is read, and a record that can no longer be read as it was found is left
    /// out then: its bytes in the chunk are zeros, and the parser reports an error there unless
    /// it is the chunk's last record. So the counts are complete only once the whole virtual
    /// file has been read, as it has after a parser has yielded all its records. A record is
    /// counted once however often its chunk is written.
    ///
    /// ```no_run
    /// use evtx::EvtxParser;
    /// use evtx::carve::CarvedEvtx;
    /// use std::fs::File;
    ///
    /// let mut carved = CarvedEvtx::new(File::open("unallocated.bin")?)?;
    /// let mut parser = EvtxParser::from_read_seek(&mut carved)?;
    /// let records = parser.records().count();
    /// drop(parser);
    /// eprintln!("{records} records, {} lone records lost", carved.lone_record_losses().total());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn lone_record_losses(&self) -> LoneRecordLosses {
        self.lone.losses()
    }

    /// Returns the number of bytes of the source that the scan skipped because they could not
    /// be read: each 4 KiB page with an unreadable byte, and up to as much again after a run of
    /// them. After 1 GiB in a row with nothing readable, the scan stops, and the rest of the
    /// source counts here. Zero for a source that reads without errors.
    pub fn unreadable_bytes(&self) -> u64 {
        self.unreadable
    }

    /// Returns the source offset of each carved chunk, by chunk number. A parser error about
    /// chunk `n` of the virtual file is about the chunk at `chunk_offsets()[n]`. The chunks of
    /// lone records, which follow the carved chunks, are not listed: use
    /// [`chunk_origins`](Self::chunk_origins) for every chunk.
    pub fn chunk_offsets(&self) -> &[u64] {
        &self.offsets
    }

    /// Returns where chunk `n` of the virtual file came from, or `None` if the virtual file has
    /// no chunk `n`.
    pub fn chunk_origin(&self, n: usize) -> Option<ChunkOrigin<'_>> {
        match n.checked_sub(self.chunks.len()) {
            None => Some(self.carved_origin(n)),
            Some(lone) => (lone < self.lone.len()).then_some(ChunkOrigin::LoneRecords),
        }
    }

    /// Returns an iterator over where each chunk of the virtual file came from, in order: the
    /// carved chunks, then the chunks of lone records.
    ///
    /// ```no_run
    /// use evtx::carve::{CarvedEvtx, ChunkOrigin};
    /// use std::fs::File;
    ///
    /// let carved = CarvedEvtx::new(File::open("disk.img")?)?;
    /// for (n, origin) in carved.chunk_origins().enumerate() {
    ///     if let ChunkOrigin::Carved(chunk) = origin
    ///         && chunk.is_reassembled()
    ///     {
    ///         eprintln!("chunk {n} at {} was reassembled from {:?}", chunk.offset, chunk.extents)
    ///     }
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn chunk_origins(&self) -> impl Iterator<Item = ChunkOrigin<'_>> + '_ {
        let carved = (0..self.chunks.len()).map(|n| self.carved_origin(n));
        let lone = std::iter::repeat_n(ChunkOrigin::LoneRecords, self.lone.len());
        carved.chain(lone)
    }

    /// Where carved chunk `n` came from.
    fn carved_origin(&self, n: usize) -> ChunkOrigin<'_> {
        let Carved {
            stored, joined_by, ..
        } = &self.chunks[n];
        ChunkOrigin::Carved(CarvedChunk {
            offset: self.offsets[n],
            extents: stored.extents(),
            compression: stored.layout().map(|layout| NtfsCompression {
                compressed_len: layout.input_len as u64,
                cluster_size: layout.units.map(|units| units.clusters.size),
            }),
            joined_by: *joined_by,
        })
    }

    /// Reads chunk `index` of the virtual file whole: the bytes that a read of the virtual
    /// file returns, and for a chunk of lone records, the records left out of it. A chunk of
    /// lone records is written again each time. An error reading the source is an error about
    /// the chunk.
    pub(crate) fn read_chunk(&mut self, index: usize) -> crate::err::Result<ChunkRead> {
        let number = index as u64;
        if let Some(lone) = index.checked_sub(self.chunks.len()) {
            let (bytes, left_out) = self
                .lone
                .write_chunk(&mut self.source, self.source_len, lone);
            return Ok(ChunkRead {
                number,
                bytes,
                lone: true,
                left_out: LeftOutRecords(left_out),
            });
        }
        let mut bytes = vec![0u8; EVTX_CHUNK_SIZE];
        self.read_carved(index, 0, &mut bytes)
            .map_err(|err| EvtxError::chunk(number, ChunkError::FailedToReadChunk(err)))?;
        Ok(ChunkRead {
            number,
            bytes,
            lone: false,
            left_out: LeftOutRecords::default(),
        })
    }

    /// The number of chunks in the virtual file.
    pub(crate) fn chunk_count(&self) -> usize {
        self.chunks.len() + self.lone.len()
    }

    /// The lone records left out of the virtual file when its chunks were planned.
    pub(crate) fn planning_losses(&self) -> LoneRecordLosses {
        self.lone.planning_losses()
    }

    /// Renders the records of each chunk of the virtual file into one buffer for each chunk,
    /// in the order in which the parser reads the chunks, as `EvtxParser::chunks_json_bytes`
    /// does for a file. A lone record that was left out of its chunk yields no error: it is
    /// counted in [`lone_record_losses`](Self::lone_record_losses). `evtx_dump --carve` prints
    /// this; it is not part of the supported API.
    #[doc(hidden)]
    pub fn rendered_chunks(
        &mut self,
        settings: crate::ParserSettings,
        options: crate::RenderOptions,
    ) -> crate::err::Result<impl Iterator<Item = crate::RenderedChunk> + '_> {
        self.seek(SeekFrom::Start(0))?;
        let oldest = crate::EvtxParser::from_read_seek(&mut *self)?.oldest_chunk() as usize;
        let validate = settings.validate_checksums;
        let count = self.chunk_count();
        let mut order = (oldest..count).chain(0..oldest);
        let chunks = std::iter::from_fn(move || {
            loop {
                let n = order.next()?;
                let number = n as u64;
                let (chunk, left_out) = match self.read_chunk(n) {
                    Ok(read) => read.parse(validate),
                    Err(err) => (Err(err), LeftOutRecords::default()),
                };
                match chunk {
                    Ok(None) => continue,
                    Ok(Some(chunk)) => return Some((Ok(chunk), number, left_out)),
                    Err(err) => return Some((Err(err), number, left_out)),
                }
            }
        });
        Ok(crate::evtx_parser::rendered_chunks_over(
            Arc::new(settings),
            chunks,
            options,
            |rendered, left_out: LeftOutRecords| {
                rendered.items.retain(|item| {
                    !matches!(item, crate::RenderedChunkItem::Failed(err) if left_out.explains(err))
                });
            },
        ))
    }

    /// Compressed chunk `index`, of which the bytes up to `end` are read: decoded from the
    /// source, its first 4 KiB alone when they are enough and the chunk is not decoded whole
    /// already, and kept for the reads after.
    fn decompressed(&mut self, index: usize, end: usize) -> io::Result<&[u8]> {
        let (decoded, len) = if self.decoded.index == Some(index) {
            return Ok(&self.decoded.bytes);
        } else if end <= SUB_BLOCK_SIZE {
            if self.head.index == Some(index) {
                return Ok(&self.head.bytes);
            }
            (&mut self.head, SUB_BLOCK_SIZE)
        } else {
            (&mut self.decoded, EVTX_CHUNK_SIZE)
        };
        let Carved { held, stored, .. } = &self.chunks[index];
        decoded.index = None;
        decoded.bytes.resize(len, 0);
        stored.materialize(
            &mut self.source,
            *held,
            len,
            &mut self.input,
            &mut decoded.bytes,
        )?;
        decoded.index = Some(index);
        Ok(&decoded.bytes)
    }

    /// Reads the bytes of carved chunk `index` from `within` into `buf`: the part of the chunk
    /// that the source has, then zeros.
    fn read_carved(&mut self, index: usize, within: usize, buf: &mut [u8]) -> io::Result<()> {
        let held = self.chunks[index].held;
        let available = held.saturating_sub(within).min(buf.len());
        if available > 0 {
            let Carved { held, stored, .. } = &self.chunks[index];
            if stored.layout().is_none() {
                let range = within..within + available;
                stored.read_raw(&mut self.source, *held, range, &mut buf[..available])?;
            } else {
                let chunk = self.decompressed(index, within + available)?;
                buf[..available].copy_from_slice(&chunk[within..within + available]);
            }
        }
        buf[available..].fill(0);
        Ok(())
    }

    /// The size of the virtual file.
    fn len(&self) -> u64 {
        let chunks = self.offsets.len() + self.lone.len();
        EVTX_FILE_HEADER_SIZE as u64 + chunks as u64 * EVTX_CHUNK_SIZE as u64
    }
}

impl<R: Read + Seek> Read for CarvedEvtx<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let position = self.position;
        let header_size = EVTX_FILE_HEADER_SIZE as u64;
        let read = if position >= self.len() || buf.is_empty() {
            0
        } else if position < header_size {
            let header = &self.header[position as usize..];
            let n = header.len().min(buf.len());
            buf[..n].copy_from_slice(&header[..n]);
            n
        } else {
            let chunk_size = EVTX_CHUNK_SIZE as u64;
            let index = ((position - header_size) / chunk_size) as usize;
            let within = ((position - header_size) % chunk_size) as usize;
            let n = buf.len().min(EVTX_CHUNK_SIZE - within);
            if let Some(lone) = index.checked_sub(self.offsets.len()) {
                let written = self.lone_chunk.as_ref().is_some_and(|(at, _)| *at == lone);
                // Its header is known without writing it: the parser reads each chunk's
                // header before it reads the chunks.
                if !written && within + n <= EVTX_CHUNK_HEADER_SIZE {
                    let header = self.lone.header(lone);
                    buf[..n].copy_from_slice(&header[within..within + n]);
                    self.position += n as u64;
                    return Ok(n);
                }
                // Written when it is read, and kept until another one is.
                if !written {
                    let (chunk, _) = self
                        .lone
                        .write_chunk(&mut self.source, self.source_len, lone);
                    self.lone_chunk = Some((lone, chunk));
                }
                let chunk = &self.lone_chunk.as_ref().expect("just written").1;
                buf[..n].copy_from_slice(&chunk[within..within + n]);
                self.position += n as u64;
                return Ok(n);
            }
            self.read_carved(index, within, &mut buf[..n])?;
            n
        };
        self.position += read as u64;
        Ok(read)
    }
}

impl<R: Read + Seek> Seek for CarvedEvtx<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let position = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.len().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
        }
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.position = position;
        Ok(position)
    }
}

/// What tells two chunks apart: see [`chunk_identity`].
type Identity = (u32, [u8; 32]);

/// The chunks in a source, in the order found, without copies (see the [module docs](self)).
struct Found {
    /// Each chunk kept, and those dropped since, which [`Found::finish`] leaves out.
    entries: Vec<Entry>,
    /// The record ID after the highest one they hold.
    next_record_id: u64,
    /// The chunks kept, by [`chunk_identity`].
    seen: HashMap<Identity, usize>,
    /// Where the bytes of the source that could not be read are, in order.
    holes: Vec<Range<u64>>,
    /// Whether lone records are looked for: then each chunk's template table is kept, for
    /// finding their templates.
    want_tables: bool,
}

/// A chunk found, with what deciding about it takes.
struct Entry {
    carved: Carved,
    identity: Identity,
    /// The CRC32 of its header: copies of a chunk have the same header.
    head_crc: u32,
    header: EvtxChunkHeader,
    /// What its bytes show: a cut one's rest is looked for once the scan is done (see
    /// [`fragments`]).
    verdict: Verdict,
    /// The offset and GUID of each template definition of its template table, when lone
    /// records are looked for.
    templates: Vec<(u32, [u8; 16])>,
    /// A copy of another chunk, found to be one after it was kept.
    dropped: bool,
}

impl Entry {
    /// The source bytes that the chunk, kept as it is, is known to own. A chunk found whole,
    /// or put together and proven by its events CRC32, owns all of its pieces. A cut chunk owns
    /// only its records up to the break, though the parser is given all of the bytes the source
    /// holds after it: they are another file's. A chunk put together because its records follow
    /// each other, which its flags say has no CRC32, owns only its first piece: the pieces after
    /// it are not proven to be its own (two pieces could fit its records alike).
    fn owned(&self) -> Vec<Range<u64>> {
        let extents = self.carved.stored.extents();
        match self.owned_len() {
            Some(len) => extents
                .first()
                .map(|first| first.start..first.end.min(first.start + len as u64))
                .into_iter()
                .collect(),
            None => extents.to_vec(),
        }
    }

    /// How much of the chunk, from its start, it is known to own (see [`Entry::owned`]), or
    /// `None` for all of it. Of a chunk in NTFS-compressed data put together by its records,
    /// none: its decoded bytes do not map to its first piece alone.
    fn owned_len(&self) -> Option<usize> {
        let extents = self.carved.stored.extents();
        if self.verdict.is_cut(&self.header) {
            Some(self.verdict.chain.end)
        } else if extents.len() > 1 && !self.verdict.crc32_matches {
            let first = extents.first().map_or(0, |first| first.end - first.start);
            Some(match self.carved.stored.layout() {
                None => first as usize,
                Some(_) => 0,
            })
        } else {
            None
        }
    }
}

impl Found {
    fn new(want_tables: bool) -> Found {
        Found {
            entries: Vec::new(),
            next_record_id: 1,
            seen: HashMap::new(),
            holes: Vec::new(),
            want_tables,
        }
    }

    /// How many bytes of the source could not be read.
    fn unreadable(&self) -> u64 {
        self.holes.iter().map(|hole| hole.end - hole.start).sum()
    }

    /// The chunk stored as `stored`, whose header is `header` and whose bytes are `chunk`, of
    /// which it holds the first `held`, and what they show (`verdict`).
    fn entry(
        &self,
        stored: Stored,
        held: usize,
        chunk: &[u8],
        header: &EvtxChunkHeader,
        verdict: &Verdict,
    ) -> Entry {
        let joined_by = (stored.extents().len() > 1).then_some(if verdict.crc32_matches {
            JoinedBy::Crc32
        } else {
            JoinedBy::RecordChain
        });
        Entry {
            carved: Carved {
                held,
                stored,
                joined_by,
            },
            identity: chunk_identity(chunk, header, verdict),
            head_crc: checksum_ieee(&chunk[..EVTX_CHUNK_HEADER_SIZE]),
            header: header.clone(),
            verdict: *verdict,
            templates: if self.want_tables {
                lone::template_table(chunk, header)
            } else {
                Vec::new()
            },
            dropped: false,
        }
    }

    /// Keeps `entry` in the place of entry `replacing`, or after the others, unless it is a
    /// copy of a chunk kept already (see [`chunk_identity`]): the same chunk in a copy of the
    /// log (a volume shadow copy, a backup) adds nothing, whether it was compressed or not,
    /// unless it holds more of the chunk. Of two copies, the one that holds more is kept, in
    /// the place of the first one; `replacing` is dropped then. Gives where the chunk is kept.
    fn store(&mut self, entry: Entry, replacing: Option<usize>) -> usize {
        let identity = entry.identity;
        let next = entry
            .header
            .record_id_range()
            .map(|ids| ids.end().saturating_add(1));
        let copy = self
            .seen
            .get(&identity)
            .copied()
            .filter(|&n| Some(n) != replacing);
        let at = match copy {
            Some(n) => {
                if self.entries[n].carved.held < entry.carved.held {
                    self.entries[n] = entry;
                }
                if let Some(old) = replacing {
                    self.remove(old);
                }
                n
            }
            None => {
                let n = match replacing {
                    Some(n) => {
                        self.unsee(n);
                        self.entries[n] = entry;
                        n
                    }
                    None => {
                        self.entries.push(entry);
                        self.entries.len() - 1
                    }
                };
                self.seen.insert(identity, n);
                n
            }
        };
        if let Some(next) = next {
            self.next_record_id = self.next_record_id.max(next);
        }
        at
    }

    /// Drops entry `n`: it is a copy of another chunk kept.
    fn remove(&mut self, n: usize) {
        self.unsee(n);
        self.entries[n].dropped = true;
    }

    fn unsee(&mut self, n: usize) {
        if self.seen.get(&self.entries[n].identity) == Some(&n) {
            self.seen.remove(&self.entries[n].identity);
        }
    }

    /// The lone records of `lone` without those whose bytes a chunk kept as it is owns: they
    /// are its records, or its slack. The scan looks for lone records past where the records
    /// of a cut chunk stop, as they can go on elsewhere: the rest of the chunk then holds them.
    fn without_owned(&self, mut lone: Vec<FoundRecord>) -> Vec<FoundRecord> {
        let mut held: Vec<Range<u64>> = self
            .entries
            .iter()
            .filter(|entry| !entry.dropped && entry.carved.stored.layout().is_none())
            .flat_map(Entry::owned)
            .collect();
        held.sort_unstable_by_key(|range| range.start);
        let mut merged: Vec<Range<u64>> = Vec::with_capacity(held.len());
        for range in held {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        lone.retain(|record| {
            let offset = record.offset();
            let after = merged.partition_point(|range| range.end <= offset);
            merged.get(after).is_none_or(|range| range.start > offset)
        });
        lone
    }

    /// The chunks kept, in order, and what finding lone records' templates needs of each.
    fn finish(self) -> (Vec<Carved>, Vec<lone::KnownChunk>) {
        let kept: Vec<Entry> = self
            .entries
            .into_iter()
            .filter(|entry| !entry.dropped)
            .collect();
        let tables = kept
            .iter()
            .map(|entry| lone::KnownChunk {
                carved: entry.carved.clone(),
                ids: entry.header.record_id_range(),
                templates: entry.templates.clone(),
                owned: entry.owned_len().unwrap_or(usize::MAX),
            })
            .collect();
        (kept.into_iter().map(|entry| entry.carved).collect(), tables)
    }
}

/// A reading of the bytes at a chunk magic as a chunk: as they are, or as the start of
/// NTFS-compressed data.
struct Reading {
    /// Where the chunk starts in the source.
    offset: u64,
    header: EvtxChunkHeader,
    /// What its bytes show, of which the reading has the first `verdict_len`.
    verdict: Verdict,
    verdict_len: usize,
    kind: Kind,
}

enum Kind {
    /// In the source as it is, up to `limit` at the latest: it also ends where the next chunk
    /// found starts.
    Raw { limit: u64 },
    /// Decoded, of which `held` bytes are kept, from `data_len` bytes of the source (see
    /// [`compressed::DecodedChunk::data_len`]).
    Lznt1 {
        held: usize,
        layout: Layout,
        data_len: usize,
    },
}

impl Reading {
    /// The part of `chunk`, the reading's bytes, that it keeps.
    fn held<'a>(&self, chunk: &'a [u8]) -> &'a [u8] {
        let held = match self.kind {
            Kind::Raw { limit } => (limit - self.offset) as usize,
            Kind::Lznt1 { held, .. } => held,
        };
        &chunk[..held.min(chunk.len())]
    }

    /// How well the reading, whose bytes are `chunk`, holds up as a chunk.
    fn score(&self, chunk: &[u8]) -> compressed::Score {
        compressed::Score::of(self.held(chunk), &self.header)
    }

    /// Where the records that hold up end in `chunk`, the reading's bytes: all of them when
    /// the events CRC32 matches, else the last whole one.
    fn verified_to(&self, chunk: &[u8]) -> usize {
        let chunk = self.held(chunk);
        if self.verdict.crc32_matches {
            self.header.free_space_offset as usize
        } else {
            compressed::whole_records(chunk, &self.header)
                .last()
                .map_or(0, |record| record.end)
        }
    }
}

/// The chunks in `source`, and what putting cut ones together needs.
fn find_chunks<R: Read + Seek>(
    source: &mut R,
    source_len: u64,
    mut lone: Option<&mut LoneSearch<'_, '_>>,
    workers: &Workers,
) -> io::Result<(Found, fragments::AfterScan)> {
    let finder = memchr::memmem::Finder::new(CHUNK_MAGIC);
    let mut ahead = DecodedAhead::new(DECODE_BUDGET);
    let mut found = Found::new(lone.is_some());
    let mut after = fragments::AfterScan::default();
    // Each block is searched with the end of the one before it in front: a chunk that starts
    // there is looked at once the block that holds the rest of it has been read, with the most
    // that decoding a chunk in NTFS-compressed data looks at. The bytes before it that can
    // start its sub-block come too, but are not searched again.
    let lookahead = EVTX_CHUNK_SIZE.max(compressed::MAX_INPUT_LEN);
    let overlap = lookahead - 1;
    let mut block = vec![0u8; compressed::BEFORE_MAGIC + overlap + SCAN_BLOCK_SIZE];
    let mut carried = 0usize;
    // How many of the carried bytes are only there to be looked at before a magic.
    let mut context = 0usize;
    // The candidate looked at as it is, the candidate decoded from NTFS-compressed data, and
    // the last chunk found as it is, which is added once it is known where it ends: the next
    // chunk found can start inside it.
    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
    let mut decoded = vec![0u8; EVTX_CHUNK_SIZE];
    let mut last_chunk = vec![0u8; EVTX_CHUNK_SIZE];
    let mut last: Option<Reading> = None;
    // The clusters with which the last compressed chunk decoded, and how much more chunks may
    // decode to.
    let mut clusters: Option<Clusters> = None;
    let mut budget = DECODE_BUDGET;
    // How much of the source has been read, and where the records of the last chunk found
    // end, or the data it was decoded from, when its events CRC32 shows that they are intact.
    let mut read_to = 0u64;
    let mut records_end = 0u64;
    // How many bytes in a row, up to `read_to`, no block could give any of, and the first
    // error.
    let mut dead_run = 0u64;
    let mut first_error = None;
    // Where the search for places where a compressed unit could start goes on, once a
    // compressed chunk has been found: until then, there is no cut one to go on with.
    let mut units_from = 0u64;

    // Where the scan ends: at the end of the source, unless it gives up before.
    let mut scan_end = source_len;

    while read_to < scan_end {
        let len = (scan_end - read_to).min(SCAN_BLOCK_SIZE as u64) as usize;
        // An unreadable region (a bad sector) is skipped, not the end of the scan: the chunks
        // around it are still worth carving.
        let unread = read_or_zero(source, read_to, &mut block[carried..carried + len]);
        let bytes = unread.map_or(0, |Unreadable { holes, error }| {
            let bytes: u64 = holes.iter().map(|hole| hole.end - hole.start).sum();
            log::warn!("carving: skipping {bytes} bytes after offset {read_to}: {error}");
            if let Some(lone) = lone.as_deref_mut() {
                lone.holes_at(&holes);
            }
            found.holes.extend(holes);
            first_error.get_or_insert(error);
            bytes
        });
        dead_run = if bytes == len as u64 {
            dead_run + bytes
        } else {
            0
        };
        let block_start = read_to - carried as u64;
        read_to += len as u64;
        budget = budget.saturating_add(DECODE_BUDGET_PER_BYTE * len as u64);
        ahead.add_budget(DECODE_BUDGET_PER_BYTE * len as u64);
        ahead.next_block();
        // A source that has stopped answering is not one with a bad sector, and could go on
        // failing without end: a directory is as long as a file can be.
        if dead_run >= GIVE_UP_AFTER && read_to < scan_end {
            log::warn!(
                "carving: nothing could be read for {dead_run} bytes, stopping at offset {read_to}"
            );
            found.holes.push(read_to..scan_end);
            scan_end = read_to;
        }
        let at_end = read_to == scan_end;
        let block_len = carried + len;
        // Of a block that gave nothing, the start is searched, for the chunks that began in
        // the block before it.
        let searched = match dead_run {
            0 => &block[..block_len],
            _ => &block[..carried + len.min(lookahead)],
        };

        // With workers, the magics are listed first, and the candidates in NTFS-compressed
        // data after the one looked at are decoded ahead (see `workers`).
        let found_magics: Option<Vec<usize>> = workers
            .are_there()
            .then(|| finder.find_iter(&searched[context..]).collect());
        let magics: Box<dyn Iterator<Item = usize>> = match &found_magics {
            Some(magics) => Box::new(magics.iter().copied()),
            None => Box::new(finder.find_iter(&searched[context..])),
        };
        for (n, at) in magics.map(|at| context + at).enumerate() {
            let offset = block_start + at as u64;
            // A chunk's records could hold the magic as data. Only intact records are skipped:
            // a chunk cut short can be followed by another chunk at any offset.
            if offset < records_end {
                continue;
            }
            let held = &searched[at..];
            // The rest of it comes with the next block.
            if held.len() < lookahead && !at_end {
                break;
            }
            // Up to where this chunk could start, as a raw chunk or in compressed data.
            let could_start = offset.saturating_sub(compressed::BEFORE_MAGIC as u64);
            if after.units_noted_from.is_some() {
                find_unit_starts(
                    &mut after.unit_starts,
                    searched,
                    block_start,
                    &mut units_from,
                    could_start,
                    records_end,
                );
            }
            // It ends at the first of its bytes that could not be read: the zeros there would
            // read as a record's values.
            let hole = next_hole(&found.holes, offset);

            // The chunk as it is. Look at the header first: most candidates are the magic by
            // chance.
            let available = held.len().min(EVTX_CHUNK_SIZE);
            let head = available.min(CHUNK_HEAD_SIZE);
            chunk[..head].copy_from_slice(&held[..head]);
            chunk[head..CHUNK_HEAD_SIZE].fill(0);
            let raw = looks_like_a_chunk(&chunk[..CHUNK_HEAD_SIZE]).map(|header| {
                chunk[head..available].copy_from_slice(&held[head..available]);
                chunk[available..].fill(0);
                Reading {
                    offset,
                    verdict: verdict(&chunk, &header),
                    verdict_len: available,
                    header,
                    kind: Kind::Raw {
                        limit: hole.min(offset + available as u64),
                    },
                }
            });
            // The chunk decoded, if the magic starts an LZNT1 sub-block.
            let sub_block = lznt1_input(searched, at, block_start, hole);
            if let (Some(magics), Some(_)) = (&found_magics, &sub_block)
                && ahead.wants(workers, at)
            {
                let candidates: Vec<Candidate<'_>> = magics[n..]
                    .iter()
                    .map(|&at| context + at)
                    .take_while(|&at| at_end || searched.len() - at >= lookahead)
                    .filter(|&at| block_start + at as u64 >= records_end)
                    .filter_map(|at| {
                        let offset = block_start + at as u64;
                        let hole = next_hole(&found.holes, offset);
                        let (start, input) = lznt1_input(searched, at, block_start, hole)?;
                        Some(Candidate { at, input, start })
                    })
                    .take(DecodedAhead::batch(workers))
                    .collect();
                ahead.decode(workers, &candidates, clusters);
            }
            let lznt1 = sub_block.and_then(|(start, input)| {
                let chunk = if found_magics.is_some() {
                    ahead.decode_chunk(at, input, start, &mut clusters, &mut budget, &mut decoded)
                } else {
                    compressed::decode_chunk(input, start, &mut clusters, &mut budget, &mut decoded)
                }?;
                Some(Reading {
                    offset: start,
                    verdict: verdict_after_crc(
                        &decoded[..chunk.held],
                        &chunk.header,
                        chunk.crc32_matches,
                    ),
                    verdict_len: chunk.held,
                    header: chunk.header,
                    kind: Kind::Lznt1 {
                        held: chunk.held,
                        layout: chunk.layout,
                        data_len: chunk.data_len,
                    },
                })
            });
            // The bytes before a raw chunk's magic can look like the start of a sub-block: the
            // reading that holds up better wins. When they hold up as well, the first 4 KiB are
            // the same both ways, a sub-block stored as it is: the raw reading wins only when
            // it shows records past them, else what follows them is LZNT1 data.
            let reading = match (raw, lznt1) {
                (Some(raw), Some(lznt1)) => match lznt1.score(&decoded).cmp(&raw.score(&chunk)) {
                    Ordering::Greater => lznt1,
                    Ordering::Less => raw,
                    Ordering::Equal if raw.verified_to(&chunk) > SUB_BLOCK_SIZE => raw,
                    Ordering::Equal => lznt1,
                },
                (None, Some(lznt1)) => lznt1,
                (Some(raw), None) => raw,
                (None, None) => continue,
            };

            // The bytes it holds are not searched for lone records. Past a byte of a raw chunk
            // that can't be read, the virtual file reads zeros: a record whose bytes are there,
            // up to the chunk's free space, is a lone record. Its slack is not searched, as that
            // of a chunk without a hole is not: the records there were deleted.
            if let Some(lone) = lone.as_deref_mut() {
                match reading.kind {
                    Kind::Raw { .. } => {
                        let mut end = offset + available as u64;
                        // A chunk cut short where its file is fragmented goes on elsewhere, and
                        // its bytes after the break are another file's: lone records are looked
                        // for there. Those that the chunk holds in the end, put together or
                        // not, are dropped once that is known (see `Found::without_owned`).
                        // A chunk with a byte that can't be read is not cut: it ends there.
                        let has_hole = hole < offset + available as u64;
                        if !has_hole && reading.verdict.is_cut(&reading.header) {
                            let records = reading.verdict.chain.end;
                            let sectors = offset + records.next_multiple_of(SECTOR) as u64;
                            end = end.min(sectors);
                        }
                        let live_end =
                            (offset + u64::from(reading.header.free_space_offset)).min(end);
                        if hole < live_end {
                            lone.chunk_at(offset..hole);
                            lone.chunk_at(live_end..end);
                        } else {
                            lone.chunk_at(offset..end);
                        }
                    }
                    Kind::Lznt1 {
                        layout, data_len, ..
                    } => {
                        let len = layout.read_len.max(data_len) as u64;
                        lone.chunk_at(reading.offset..reading.offset + len);
                    }
                }
            }
            // The last chunk found ends where this one starts, if not before.
            if let Some(last) = last.take() {
                add_raw(
                    &mut found,
                    &mut after,
                    last,
                    &mut last_chunk,
                    reading.offset,
                );
            }
            // The places where a compressed unit could start are noted from where the first
            // compressed chunk could start on: those before it are looked for only if a cut
            // one is found (see `fragments::reassemble`).
            if matches!(reading.kind, Kind::Lznt1 { .. }) && after.units_noted_from.is_none() {
                after.units_noted_from = Some(could_start);
                units_from = could_start;
            }
            if reading.verdict.proven {
                records_end = match reading.kind {
                    Kind::Raw { .. } => offset + u64::from(reading.header.free_space_offset),
                    // The magics in the data that it was decoded from are its own data.
                    Kind::Lznt1 { data_len, .. } => reading.offset + data_len as u64,
                };
            }
            match reading.kind {
                Kind::Raw { .. } => {
                    std::mem::swap(&mut chunk, &mut last_chunk);
                    last = Some(reading);
                }
                Kind::Lznt1 { held, layout, .. } => {
                    let held = whole_records_len(&decoded, &reading.header, held);
                    let stored = Stored::whole(reading.offset, layout.read_len, Some(layout));
                    add(&mut found, &mut after, &reading, &mut decoded, held, stored);
                }
            }
        }
        // The places where a compressed unit could start, up to where the chunks that start in
        // the next block could start.
        let units_to = if at_end {
            block_start + searched.len() as u64
        } else {
            (block_start + searched.len() as u64).saturating_sub(lookahead as u64)
        };
        if after.units_noted_from.is_some() {
            find_unit_starts(
                &mut after.unit_starts,
                searched,
                block_start,
                &mut units_from,
                units_to,
                records_end,
            );
        }
        let searched_len = searched.len();
        let searched_again = overlap.min(block_len);
        context = compressed::BEFORE_MAGIC.min(block_len - searched_again);
        carried = context + searched_again;
        match lone.as_deref_mut() {
            // Searched for lone records, now that the chunks that start in it are known: up
            // to where a chunk whose magic is in the bytes carried over to the next block
            // could start, as a raw chunk or in compressed data.
            Some(lone) => {
                let len = if at_end {
                    searched_len
                } else {
                    searched_len
                        .saturating_sub(lookahead - EVTX_CHUNK_SIZE + compressed::BEFORE_MAGIC)
                };
                let done = std::mem::take(&mut block);
                block = lone.hand_off(done, block_start, len, at_end, block_len, carried);
            }
            None => block.copy_within(block_len - carried..block_len, 0),
        }
    }
    if let Some(last) = last {
        add_raw(&mut found, &mut after, last, &mut last_chunk, u64::MAX);
    }
    after.budget = budget;
    match first_error {
        Some(error) if found.unreadable() == source_len => Err(error),
        _ => Ok((found, after)),
    }
}

/// Where the first byte of the source at or after `offset` that could not be read is, in
/// `holes`, or `u64::MAX`.
fn next_hole(holes: &[Range<u64>], offset: u64) -> u64 {
    let next = holes.partition_point(|hole| hole.end <= offset);
    holes.get(next).map_or(u64::MAX, |hole| hole.start)
}

/// Where the LZNT1 sub-block that holds the chunk magic at `at` in `searched` starts in the
/// source, if the bytes before the magic can start one, and the bytes that decoding the chunk
/// there may look at: up to `hole`, the first byte that could not be read. `searched` holds
/// the source from `block_start`.
fn lznt1_input(searched: &[u8], at: usize, block_start: u64, hole: u64) -> Option<(u64, &[u8])> {
    let before = &searched[at.saturating_sub(compressed::BEFORE_MAGIC)..at];
    let back = compressed::sub_block_before(before)?;
    let start = block_start + (at - back) as u64;
    let input = &searched[at - back..];
    let len = input.len().min(compressed::MAX_INPUT_LEN);
    let len = len.min(hole.saturating_sub(start) as usize);
    Some((start, &input[..len]))
}

/// Notes the places from `from` up to `to` in the source, at 512-byte sectors and not before
/// `skip`, where a compressed unit could start (see [`compressed::unit_start`]). `block` holds
/// the source from `block_start`, with a sub-block's length and more after `to`. Moves `from` to
/// `to`.
pub(super) fn find_unit_starts(
    starts: &mut Vec<u64>,
    block: &[u8],
    block_start: u64,
    from: &mut u64,
    to: u64,
    skip: u64,
) {
    let start = (*from)
        .max(block_start)
        .max(skip)
        .next_multiple_of(SECTOR as u64);
    let end = to.min(block_start + block.len() as u64);
    if start < end && starts.len() < fragments::MAX_UNIT_STARTS {
        let (first, last) = ((start - block_start) as usize, (end - block_start) as usize);
        // The high byte of the sub-block header that each sector would start with.
        let highs = &block[first + 1..(last + 1).min(block.len())];
        for (n, &high) in highs.iter().step_by(SECTOR).enumerate() {
            let at_block = first + n * SECTOR;
            let at = block_start + at_block as u64;
            // Checked here first, as most sectors fail it.
            if high & 0x70 == 0x30 && compressed::unit_start(&block[at_block..]) {
                if starts.len() == fragments::MAX_UNIT_STARTS {
                    log::warn!(
                        "carving: too many places where a compressed unit could start; those \
                         past offset {at} are not looked at for the rest of cut chunks"
                    );
                    break;
                }
                starts.push(at);
            }
        }
    }
    *from = (*from).max(to);
}

/// Adds the chunk that `reading` found as it is, whose bytes are in `chunk`, and which ends at
/// `end` if not before.
fn add_raw(
    found: &mut Found,
    after: &mut fragments::AfterScan,
    reading: Reading,
    chunk: &mut [u8],
    end: u64,
) {
    let Kind::Raw { limit } = reading.kind else {
        return;
    };
    let held = (end.min(limit) - reading.offset) as usize;
    let held = whole_records_len(chunk, &reading.header, held);
    let stored = Stored::whole(reading.offset, held, None);
    add(found, after, &reading, chunk, held, stored);
}

/// Adds the chunk that `reading` found, stored as `stored`, of which `chunk` holds `held`
/// bytes (see [`whole_records_len`]), unless it is a copy of one added already (see
/// [`Found::store`]).
fn add(
    found: &mut Found,
    after: &mut fragments::AfterScan,
    reading: &Reading,
    chunk: &mut [u8],
    held: usize,
    stored: Stored,
) {
    let header = &reading.header;
    chunk[held..].fill(0);
    // Less of it than the reading had can show less.
    let verdict = if held >= reading.verdict_len {
        reading.verdict
    } else {
        verdict_after_crc(chunk, header, reading.verdict.crc32_matches)
    };
    // The next chunk of the log, which starts with the record ID after a cut chunk's last,
    // shows where the cut chunk's last piece ends: copies count too, as each copy of a log
    // can be fragmented elsewhere.
    after.note_chunk_start(fragments::ChunkStart {
        first_id: header.first_event_record_id,
        offset: reading.offset,
        compressed: stored.layout().is_some(),
    });
    let entry = found.entry(stored, held, chunk, header, &verdict);
    found.store(entry, None);
}

/// What a read had to give up.
struct Unreadable {
    /// Where, in order. Never empty.
    holes: Vec<Range<u64>>,
    /// The first error.
    error: io::Error,
}

/// Fills `buf` with the bytes of the source at `offset`. If that fails, it reads them a page
/// at a time, leaves zeros for what can't be read, and says where that is.
///
/// A read of a bad sector can take seconds, and a block has 2048 pages. So each read that
/// goes the way of the one before it asks for twice as much: a region that is all bad, or all
/// good, costs a few reads. A larger read that fails after one that worked is tried again as
/// one page, so no page that can be read is given up before a bad one. After a run of bad
/// pages, up to as much again is given up.
fn read_or_zero<R: Read + Seek>(source: &mut R, offset: u64, buf: &mut [u8]) -> Option<Unreadable> {
    let mut read = |offset: u64, buf: &mut [u8]| {
        source
            .seek(SeekFrom::Start(offset))
            .and_then(|_| source.read_exact(buf))
    };
    let error = read(offset, buf).err()?;
    let mut holes: Vec<Range<u64>> = Vec::new();
    let mut done = 0usize;
    let mut pages = 1u64;
    let mut last_worked = false;
    while done < buf.len() {
        let at = offset + done as u64;
        let to_page_end = UNREADABLE_STEP - at % UNREADABLE_STEP;
        let wanted = to_page_end + (pages - 1) * UNREADABLE_STEP;
        let step = ((buf.len() - done) as u64).min(wanted) as usize;
        let part = &mut buf[done..done + step];
        let worked = read(at, part).is_ok();
        if !worked && last_worked && pages > 1 {
            (pages, last_worked) = (1, false);
            continue;
        }
        if !worked {
            part.fill(0);
            match holes.last_mut() {
                Some(hole) if hole.end == at => hole.end += step as u64,
                _ => holes.push(at..at + step as u64),
            }
        }
        pages = if worked == last_worked { pages * 2 } else { 1 };
        last_worked = worked;
        done += step;
    }
    // Nothing given up: the error did not come back.
    (!holes.is_empty()).then_some(Unreadable { holes, error })
}

/// How much of a chunk of which the source holds only the first `held` bytes to read: up to
/// the first of its live records that the source doesn't hold whole. The parser would read the
/// rest of that record from what follows (zeros, or another chunk) as if it were its own.
fn whole_records_len(chunk: &[u8], header: &EvtxChunkHeader, held: usize) -> usize {
    let live_end = header.free_space_offset as usize;
    if held >= live_end {
        return held;
    }
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    // Walk the live records as the parser does, from one to the next.
    while at < live_end {
        if at + EVTX_RECORD_HEADER_SIZE > held {
            return at.min(held);
        }
        let (Some(size), Some(id)) = (
            bytes::read_u32_le(chunk, at + 4),
            bytes::read_u64_le(chunk, at + 8),
        ) else {
            break;
        };
        let end = at.saturating_add(size as usize);
        // Past a damaged record, the parser looks for the next live record itself.
        if !chunk[at..].starts_with(EVTX_RECORD_MAGIC)
            || (size as usize) < EVTX_RECORD_HEADER_SIZE
            || end > live_end
        {
            break;
        }
        if end > held {
            return at;
        }
        if id == header.last_event_record_id {
            break;
        }
        at = end;
    }
    held
}

/// Whether a chunk header is that of a chunk rather than the magic by chance: its fields are
/// in range, and its header CRC32 matches or a record starts right after it. Gives the chunk's
/// header if so. Reads only the header and the 4 bytes after it.
fn looks_like_a_chunk(chunk: &[u8]) -> Option<EvtxChunkHeader> {
    let header = EvtxChunkHeader::from_bytes(chunk).ok()?;
    let in_range = header.header_size == 128
        && (EVTX_CHUNK_HEADER_SIZE as u32..=EVTX_CHUNK_SIZE as u32)
            .contains(&header.free_space_offset)
        && header.last_event_record_data_offset < header.free_space_offset
        && header.first_event_record_number <= header.last_event_record_number
        && header.record_id_range().is_some();
    if !in_range {
        return None;
    }
    (chunk_header_crc(chunk) == header.header_chunk_checksum
        || chunk[EVTX_CHUNK_HEADER_SIZE..].starts_with(EVTX_RECORD_MAGIC))
    .then_some(header)
}

/// Tells chunks apart: two chunks whose header and records, up to the free space, have the same
/// CRC32 and whose record range is the same are taken to be the same chunk. Their slack, after
/// the free space offset, is not compared. When the chunk's events CRC32 matches (`verdict`),
/// that is the CRC32 of its records, which is not computed again.
fn chunk_identity(chunk: &[u8], header: &EvtxChunkHeader, verdict: &Verdict) -> Identity {
    let mut range = [0u8; 32];
    range.copy_from_slice(&chunk[8..40]);
    let live = (header.free_space_offset as usize).min(chunk.len());
    let crc32 = if verdict.crc32_matches && live > EVTX_CHUNK_HEADER_SIZE {
        let mut crc32 = crc32fast::Hasher::new();
        crc32.update(&chunk[..EVTX_CHUNK_HEADER_SIZE]);
        let records = (live - EVTX_CHUNK_HEADER_SIZE) as u64;
        crc32.combine(&crc32fast::Hasher::new_with_initial_len(
            header.events_checksum,
            records,
        ));
        crc32.finalize()
    } else {
        checksum_ieee(&chunk[..live])
    };
    (crc32, range)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvtxParser, ParserSettings};
    use std::collections::BTreeSet;
    use std::io::Cursor;

    /// Carves `image` on one thread, and checks that 2, 4 and 8 threads find the same and give
    /// the same virtual file (as `carve_everywhere` in `tests/fixtures.rs` does).
    pub(super) fn carve(image: Vec<u8>) -> CarvedEvtx<Cursor<Vec<u8>>> {
        let carve = |threads| {
            let options = CarveOptions::new().threads(threads);
            CarvedEvtx::with_options(Cursor::new(image.clone()), options).unwrap()
        };
        let everything = |carved: &mut CarvedEvtx<Cursor<Vec<u8>>>| {
            let found = format!(
                "{:?}",
                (
                    carved.chunk_offsets(),
                    carved.chunk_origins().collect::<Vec<_>>(),
                    carved.lone_records(),
                    carved.template_manifests(),
                    carved.lone_record_losses(),
                    carved.unreadable_bytes(),
                )
            );
            let mut file = Vec::new();
            carved.seek(SeekFrom::Start(0)).unwrap();
            carved.read_to_end(&mut file).unwrap();
            carved.seek(SeekFrom::Start(0)).unwrap();
            (found, file)
        };
        let mut one = carve(1);
        let (found, file) = everything(&mut one);
        for threads in [2, 4, 8] {
            let (found_now, file_now) = everything(&mut carve(threads));
            assert_eq!(found_now, found, "what a carve on {threads} threads finds");
            assert!(
                file_now == file,
                "the virtual file of a carve on {threads} threads"
            );
        }
        one
    }

    fn record_ids(parser: &mut EvtxParser<impl crate::evtx_parser::ReadSeek>) -> BTreeSet<u64> {
        parser
            .records()
            .map(|record| record.unwrap().event_record_id)
            .collect()
    }

    /// A source that counts the reads of it, and the bytes they give.
    pub(super) struct Counting<R> {
        inner: R,
        pub(super) reads: usize,
        pub(super) bytes: u64,
    }

    impl<R> Counting<R> {
        pub(super) fn new(inner: R) -> Self {
            Counting {
                inner,
                reads: 0,
                bytes: 0,
            }
        }
    }

    impl<R: Read> Read for Counting<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            let n = self.inner.read(buf)?;
            self.bytes += n as u64;
            Ok(n)
        }
    }

    impl<R: Seek> Seek for Counting<R> {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    /// A source whose bytes in `bad` can't be read, like a disk with bad sectors.
    struct BadSectors {
        inner: Cursor<Vec<u8>>,
        bad: std::ops::Range<u64>,
    }

    impl Read for BadSectors {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let start = self.inner.position();
            let end = start + buf.len() as u64;
            if start < self.bad.end && self.bad.start < end {
                return Err(io::Error::other("bad sector"));
            }
            self.inner.read(buf)
        }
    }

    impl Seek for BadSectors {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn an_unreadable_region_does_not_end_the_scan() {
        let log = include_bytes!("../samples/security.evtx");
        let chunks = &log[EVTX_FILE_HEADER_SIZE..];
        // A bad region, then the log's chunks past the first scan block.
        let mut image = vec![0u8; SCAN_BLOCK_SIZE + 4096];
        image.extend_from_slice(chunks);
        let source = BadSectors {
            inner: Cursor::new(image),
            bad: 512..1024,
        };
        let carved = CarvedEvtx::new(source).unwrap();
        assert!(!carved.chunk_offsets().is_empty());
        assert_eq!(carved.chunk_offsets()[0], (SCAN_BLOCK_SIZE + 4096) as u64);
        assert_eq!(carved.unreadable_bytes(), 4096);
    }

    #[test]
    fn a_bad_sector_costs_its_page_and_not_the_chunks_near_it() {
        let log = include_bytes!("../samples/security.evtx");
        let expected = record_ids(&mut EvtxParser::from_buffer(log.to_vec()).unwrap());
        let chunks = &log[EVTX_FILE_HEADER_SIZE..];
        // A bad sector, and the log's chunks 1 MiB after it, in the same scan block.
        let mut image = vec![0u8; 1 << 20];
        image.extend_from_slice(chunks);
        let source = BadSectors {
            inner: Cursor::new(image),
            bad: 512..1024,
        };
        let carved = CarvedEvtx::new(source).unwrap();
        assert_eq!(carved.chunk_offsets().len(), 26);
        assert_eq!(carved.unreadable_bytes(), 4096);
        let mut parser = EvtxParser::from_read_seek(carved).unwrap();
        assert_eq!(record_ids(&mut parser), expected);
    }

    #[test]
    fn a_chunk_with_a_bad_sector_ends_there() {
        let log = include_bytes!("../samples/security.evtx");
        let chunks = &log[EVTX_FILE_HEADER_SIZE..];
        // Records 1 to 9 are whole in the first chunk's first 8 KiB, and the page after that,
        // where record 10 goes on, is bad: zeros there would read as its values. The second
        // chunk starts at record 92. The chunk is in the first scan block, and then astride
        // the first two.
        for chunks_at in [0, SCAN_BLOCK_SIZE - 4096] {
            let mut image = vec![0u8; chunks_at];
            image.extend_from_slice(chunks);
            let bad = chunks_at as u64 + 8192;
            let source = || BadSectors {
                inner: Cursor::new(image.clone()),
                bad: bad..bad + 8,
            };
            let chunks_only = CarveOptions::new().scan(Scan::ChunksOnly);
            let carved = CarvedEvtx::with_options(source(), chunks_only).unwrap();
            assert_eq!(carved.chunk_offsets().len(), 26);
            assert_eq!(carved.unreadable_bytes(), 4096);
            let mut parser = EvtxParser::from_read_seek(carved).unwrap();
            let ids = record_ids(&mut parser);
            assert_eq!(ids.len(), 9 + (2261 - 91));
            assert!(ids.range(..92).eq(&(1..=9).collect::<BTreeSet<u64>>()));

            // The records whose bytes are all past the bad page are found on their own.
            let carved = CarvedEvtx::new(source()).unwrap();
            let lone = carved.lone_records().len();
            assert!(lone > 50, "{lone}");
            let mut parser = EvtxParser::from_read_seek(carved).unwrap();
            let all = record_ids(&mut parser);
            assert!(all.is_superset(&ids));
            assert_eq!(all.len(), ids.len() + lone);
        }
    }

    #[test]
    fn a_magic_that_straddles_two_scan_blocks_is_found() {
        let log = include_bytes!("../samples/security.evtx");
        let chunk = &log[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE];
        for before_block_end in 1..CHUNK_MAGIC.len() {
            let mut image = vec![0u8; SCAN_BLOCK_SIZE - before_block_end];
            image.extend_from_slice(chunk);
            let carved = carve(image);
            let at = (SCAN_BLOCK_SIZE - before_block_end) as u64;
            assert_eq!(carved.chunk_offsets(), [at]);
        }
    }

    #[test]
    fn a_source_that_cannot_be_read_is_an_error() {
        let source = BadSectors {
            inner: Cursor::new(vec![0u8; 3 * SCAN_BLOCK_SIZE]),
            bad: 0..u64::MAX,
        };
        let error = CarvedEvtx::new(source).err().unwrap();
        assert_eq!(error.to_string(), "bad sector");
    }

    #[test]
    fn a_first_block_that_cannot_be_read_does_not_hide_the_rest() {
        let log = include_bytes!("../samples/security.evtx");
        let mut image = vec![0u8; SCAN_BLOCK_SIZE];
        image.extend_from_slice(&log[EVTX_FILE_HEADER_SIZE..]);
        let source = BadSectors {
            inner: Cursor::new(image),
            bad: 0..SCAN_BLOCK_SIZE as u64,
        };
        let carved = CarvedEvtx::new(source).unwrap();
        assert_eq!(carved.chunk_offsets().len(), 26);
        assert_eq!(carved.unreadable_bytes(), SCAN_BLOCK_SIZE as u64);
    }

    /// A source of `len` bytes that holds `start` and fails every read after it: a device that
    /// went away, or (with nothing in `start`) a directory, which is as long as a file can be.
    struct Gone {
        start: BadSectors,
        len: u64,
    }

    impl Gone {
        fn after(start: Vec<u8>, len: u64) -> Self {
            let bad = start.len() as u64..u64::MAX;
            let inner = Cursor::new(start);
            Gone {
                start: BadSectors { inner, bad },
                len,
            }
        }
    }

    impl Read for Gone {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.start.inner.position() >= self.start.bad.start {
                return Err(io::Error::other("gone"));
            }
            self.start.read(buf)
        }
    }

    impl Seek for Gone {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            match pos {
                SeekFrom::End(0) => Ok(self.len),
                pos => self.start.seek(pos),
            }
        }
    }

    #[test]
    fn a_source_that_stops_answering_ends_the_scan() {
        let len = i64::MAX as u64;
        let error = CarvedEvtx::new(Gone::after(Vec::new(), len)).err().unwrap();
        assert_eq!(error.to_string(), "gone");

        // What was found before it went is kept.
        let log = include_bytes!("../samples/security.evtx");
        let start = log[EVTX_FILE_HEADER_SIZE..].to_vec();
        let held = start.len() as u64;
        let carved = CarvedEvtx::new(Gone::after(start, len)).unwrap();
        assert_eq!(carved.chunk_offsets().len(), 26);
        assert_eq!(carved.unreadable_bytes(), len - held);
    }

    #[test]
    fn a_run_of_bad_pages_costs_few_reads() {
        let mut source = Counting::new(BadSectors {
            inner: Cursor::new(vec![1u8; SCAN_BLOCK_SIZE]),
            bad: 4096..1 << 20,
        });
        let mut buf = vec![0u8; SCAN_BLOCK_SIZE];
        let unreadable = read_or_zero(&mut source, 0, &mut buf).unwrap();
        // The first page is read, and no more is given up than as much again as is bad.
        let [hole] = &unreadable.holes[..] else {
            panic!("{:?}", unreadable.holes)
        };
        assert_eq!(hole.start, 4096);
        assert!(((1 << 20)..(2 << 20)).contains(&hole.end), "{hole:?}");
        assert!(buf[..4096].iter().all(|&b| b == 1));
        assert!(buf[4096..hole.end as usize].iter().all(|&b| b == 0));
        assert!(buf[hole.end as usize..].iter().all(|&b| b == 1));
        assert!(source.reads < 64, "{}", source.reads);
    }

    #[test]
    fn carves_the_chunks_of_a_log_buried_in_noise() {
        let log = include_bytes!("../samples/security.evtx");
        let expected = record_ids(&mut EvtxParser::from_buffer(log.to_vec()).unwrap());

        // Noise, then the log's chunks at an odd offset without its file header, then the
        // first two chunks again (a copy), then a chunk magic by chance.
        let chunks = &log[EVTX_FILE_HEADER_SIZE..];
        let mut image: Vec<u8> = (0..100_003u32).map(|i| (i * 7 + 3) as u8).collect();
        let chunks_at = image.len() as u64;
        image.extend_from_slice(chunks);
        image.extend_from_slice(&[0xAB; 1234]);
        image.extend_from_slice(&chunks[..2 * EVTX_CHUNK_SIZE]);
        image.extend_from_slice(b"ElfChnk\0 but not a chunk");
        image.extend_from_slice(&[0; 4096]);

        let carved = carve(image);
        // The file has room for more chunks than it has used, and those are zeros.
        let offsets: Vec<u64> = (0..chunks.len() / EVTX_CHUNK_SIZE)
            .filter(|i| chunks[i * EVTX_CHUNK_SIZE..].starts_with(CHUNK_MAGIC))
            .map(|i| chunks_at + (i * EVTX_CHUNK_SIZE) as u64)
            .collect();
        assert_eq!(offsets.len(), 26);
        assert_eq!(carved.chunk_offsets(), offsets);

        let mut parser = EvtxParser::from_read_seek(carved)
            .unwrap()
            .with_configuration(ParserSettings::new().validate_checksums(true));
        assert_eq!(record_ids(&mut parser), expected);
    }

    #[test]
    fn copies_of_a_chunk_with_other_slack_are_one_chunk_and_the_fuller_copy_is_kept() {
        let log = include_bytes!("../samples/security.evtx");
        let chunk =
            |n: usize| &log[EVTX_FILE_HEADER_SIZE + n * EVTX_CHUNK_SIZE..][..EVTX_CHUNK_SIZE];
        let free = EvtxChunkHeader::from_bytes(chunk(2))
            .unwrap()
            .free_space_offset as usize;
        // A copy of chunk 2 with other bytes in its slack, cut short there by chunk 3, and then
        // chunk 2 whole.
        let mut image = vec![0u8; 512];
        let mut cut = chunk(2)[..free + 300].to_vec();
        cut[free..].fill(0x5A);
        image.extend_from_slice(&cut);
        let next_at = image.len() as u64;
        image.extend_from_slice(chunk(3));
        let whole_at = image.len() as u64;
        image.extend_from_slice(chunk(2));
        image.extend_from_slice(&[0; 4096]);

        let mut carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [whole_at, next_at]);
        let mut read = vec![0u8; EVTX_CHUNK_SIZE];
        carved
            .seek(SeekFrom::Start(EVTX_FILE_HEADER_SIZE as u64))
            .unwrap();
        carved.read_exact(&mut read).unwrap();
        assert_eq!(read, chunk(2));
    }

    #[test]
    fn a_chunk_cut_short_by_the_end_of_the_source_still_parses() {
        let log = include_bytes!("../samples/security.evtx");
        let first = &log[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE];
        let chunk = EvtxChunkHeader::from_bytes(first).unwrap();
        // Cut right after its last record.
        let image = first[..chunk.free_space_offset as usize].to_vec();

        let carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [0]);
        let mut parser = EvtxParser::from_read_seek(carved).unwrap();
        let ids = record_ids(&mut parser);
        assert_eq!(
            (ids.first().copied(), ids.last().copied()),
            (
                Some(chunk.first_event_record_id),
                Some(chunk.last_event_record_id)
            )
        );
    }

    /// The IDs of the records of each chunk of `carved`, which must all parse.
    fn ids_by_chunk(carved: CarvedEvtx<Cursor<Vec<u8>>>, recover: bool) -> Vec<Vec<u64>> {
        let settings = ParserSettings::new().recover_records(recover);
        let mut parser = EvtxParser::from_read_seek(carved)
            .unwrap()
            .with_configuration(settings.clone());
        let settings = std::sync::Arc::new(settings);
        parser
            .chunks()
            .map(|chunk| {
                let mut chunk = chunk.unwrap();
                let mut chunk = chunk.parse(settings.clone()).unwrap();
                let ids = chunk.iter().map(|record| record.unwrap().event_record_id);
                ids.collect()
            })
            .collect()
    }

    #[test]
    fn a_chunk_cut_short_by_another_chunk_does_not_hide_it() {
        let log = include_bytes!("../samples/security.evtx");
        let chunks = &log[EVTX_FILE_HEADER_SIZE..];
        // The first 4 KiB of the first chunk (the rest was overwritten), then the second chunk.
        let mut image = chunks[..4096].to_vec();
        image.extend_from_slice(&chunks[EVTX_CHUNK_SIZE..2 * EVTX_CHUNK_SIZE]);

        let carved = carve(image.clone());
        assert_eq!(carved.chunk_offsets(), [0, 4096]);
        // Records 1 and 2 are whole in the first 4 KiB. The first chunk doesn't read the
        // second one's bytes as its own: its string table would point into them.
        for recover in [false, true] {
            let carved = carve(image.clone());
            let ids = ids_by_chunk(carved, recover);
            assert_eq!(ids, [vec![1, 2], (92..=177).collect()], "{recover}");
        }
    }

    #[test]
    fn a_chunk_cut_short_by_a_chunk_of_another_log_keeps_to_its_records() {
        let security = include_bytes!("../samples/security.evtx");
        let system = include_bytes!("../samples/system.evtx");
        // Half of security's first chunk (records 1 to 91), then system's (records 1 to 108),
        // whose IDs the first chunk's walk would take for its own.
        let mut image = security[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 32768].to_vec();
        image.extend_from_slice(&system[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 65536]);

        let carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [0, 32768]);
        // Records 1 to 42 are whole in the first 32 KiB.
        let ids = ids_by_chunk(carved, true);
        assert_eq!(ids, [(1..=42).collect::<Vec<_>>(), (1..=108).collect()]);
    }

    #[test]
    fn a_record_cut_short_by_the_end_of_the_source_is_left_out() {
        let log = include_bytes!("../samples/security.evtx");
        // Records 1 to 9 are whole in the first 8 KiB, and record 10 starts there: the zeros
        // after the cut would read as its values.
        let image = log[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 8192].to_vec();
        for recover in [false, true] {
            let carved = carve(image.clone());
            assert_eq!(ids_by_chunk(carved, recover), [(1..=9).collect::<Vec<_>>()]);
        }
    }

    #[test]
    fn a_chunk_without_crc32s_does_not_hide_the_chunk_that_cut_it_short() {
        // Its header says that its records run to 22400, and it has no CRC32 to show that they
        // are intact.
        let no_crc32 = include_bytes!("../samples/Application_no_crc32.evtx");
        let security = include_bytes!("../samples/security.evtx");
        let mut image = no_crc32[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 8192].to_vec();
        image.extend_from_slice(&security[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 65536]);

        let carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [0, 8192]);
    }

    #[test]
    fn a_chunk_header_cut_short_is_not_an_error() {
        let log = include_bytes!("../samples/security.evtx");
        let image = log[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 300].to_vec();
        let carved = carve(image);
        assert!(carved.chunk_offsets().is_empty());
    }

    #[test]
    fn a_source_without_chunks_is_an_empty_log() {
        let carved = carve(vec![0u8; 10_000]);
        assert!(carved.chunk_offsets().is_empty());
        let mut parser = EvtxParser::from_read_seek(carved).unwrap();
        assert!(record_ids(&mut parser).is_empty());
    }

    /// What putting the cut chunks of a source together did.
    struct Searched {
        /// How many records and chunks found elsewhere it looked at.
        looked: u64,
        /// How many bytes of the source it read.
        read: u64,
        /// The cut chunks that the scan found, and the record IDs that would come next in them.
        cut: usize,
        next_ids: BTreeSet<u64>,
    }

    /// Scans `image` and puts its cut chunks together, with a decoding budget of `budget` when
    /// it is given.
    fn search_in(image: Vec<u8>, budget: Option<u64>) -> Searched {
        let len = image.len() as u64;
        let mut source = Counting::new(Cursor::new(image));
        let (mut found, mut after) = find_chunks(&mut source, len, None, &Workers::new(1)).unwrap();
        after.budget = budget.unwrap_or(after.budget);
        let cut: Vec<&Entry> = found
            .entries
            .iter()
            .filter(|entry| entry.verdict.is_cut(&entry.header))
            .collect();
        let next_ids = cut
            .iter()
            .map(|entry| entry.verdict.chain.next_id)
            .collect();
        let cut = cut.len();
        let scanned = source.bytes;
        let outcome = fragments::reassemble(&mut source, len, &mut found, after, &[]);
        Searched {
            looked: outcome.looked,
            read: source.bytes - scanned,
            cut,
            next_ids,
        }
    }

    #[test]
    fn cut_chunks_past_the_budget_are_not_read_nor_compared_with_each_other() {
        // Headers of chunks, each with other record IDs, and none of their records.
        let log = include_bytes!("../samples/security.evtx");
        let chunk = &log[EVTX_FILE_HEADER_SIZE..][..EVTX_CHUNK_SIZE];
        let count = 2000u64;
        let mut image = Vec::new();
        for n in 0..count {
            let mut head = chunk[..520].to_vec();
            let first = 1_000 * n + 1;
            head[24..32].copy_from_slice(&first.to_le_bytes());
            head[32..40].copy_from_slice(&(first + 90).to_le_bytes());
            image.extend_from_slice(&head);
        }
        let searched = search_in(image, Some(0));
        assert_eq!(searched.cut, count as usize);
        // Reading 64 KiB of each before charging it to the budget read 131 MB here, and looking
        // for a copy among all the chunks found looked at 8,000,000.
        assert!(searched.read <= 1 << 16, "{} bytes read", searched.read);
        assert!(
            searched.looked <= 16 * count,
            "{} looked at for {count} cut chunks",
            searched.looked
        );
    }

    #[test]
    fn many_cut_compressed_chunks_and_units_holding_their_next_record_stay_linear() {
        let log = include_bytes!("../samples/ntfs_compressed/post-Security_c512.bin");
        // The first compressed chunk cut in its third unit, 50 times, each a little different.
        let magic = memchr::memmem::find(log, CHUNK_MAGIC).unwrap();
        let data = if log[magic - 2..magic] == [0xFF, 0x3F] {
            magic - 2
        } else {
            magic - 3
        };
        let mut image = Vec::new();
        for n in 0..50u8 {
            let mut piece = log[..11264].to_vec();
            piece[data + 600] ^= n + 1;
            image.extend_from_slice(&piece);
            image.resize(image.len().next_multiple_of(512), 0);
        }
        let Searched { cut, next_ids, .. } = search_in(image.clone(), None);
        assert!(cut >= 40, "{cut} cut compressed chunks");
        // Units stored as they are, each holding the records that would come after the breaks,
        // but at odd places in what they decode to: no unit of a chunk starts there.
        for _ in 0..500 {
            let mut unit = vec![0xFF, 0x3F];
            let mut data = vec![0u8; SUB_BLOCK_SIZE];
            for (n, id) in next_ids.iter().enumerate() {
                let at = 101 + 16 * n;
                data[at..at + 4].copy_from_slice(EVTX_RECORD_MAGIC);
                data[at + 8..at + 16].copy_from_slice(&id.to_le_bytes());
            }
            unit.extend_from_slice(&data);
            unit.extend_from_slice(&[0, 0]);
            image.extend_from_slice(&unit);
            image.resize(image.len().next_multiple_of(512), 0);
        }
        let looked = search_in(image, None).looked;
        // Looking at every unit that holds the next record, for each cut chunk, looked at
        // 22,636 here, and grows with the units; now 90.
        assert!(
            looked <= 16 * cut as u64,
            "{looked} looked at for {cut} cut chunks"
        );
    }
}
