//! Carving EVTX chunks out of raw data: a disk image, unallocated space, a memory dump or a
//! damaged file whose header is gone.
//!
//! A chunk is self-contained: 64 KiB that start with `ElfChnk\0` and hold the records, string
//! table and templates they need. [`CarvedEvtx`] scans a source for chunk headers, keeps the
//! ones that look like real chunks, drops copies of a chunk it already has, and presents them to
//! [`EvtxParser`] as a virtual EVTX file: a file header it makes up, then each carved chunk in
//! the order found. The parser reads that file as it reads any log, starting at the chunk with
//! the lowest record ID and wrapping around, so records come out from that chunk on and not from
//! the first found. So everything the parser does works on carved chunks too, including
//! recovering stale records from their slack (`ParserSettings::recover_records`).
//!
//! Two chunks are copies when their header and records, up to the chunk's free space, are the
//! same: the same log in a volume shadow copy or a backup. Their slack, after the records, is
//! not compared. Of two copies, the one of which the source holds more bytes is kept, at the
//! place of the first one found: a copy cut short in its slack, or a chunk of a log that NTFS
//! compressed, which keeps less of its slack, gives way to a whole copy. A copy cut short in its
//! records is a chunk of its own.
//!
//! # Lone records
//!
//! A record whose chunk header is gone (overwritten, or in a cluster that is lost while the
//! rest of the chunk lies elsewhere) is not inside any carved chunk. [`CarvedEvtx`] finds such
//! records too, unless [`CarveOptions::lone_records`] says not to: each record magic outside
//! the carved chunks whose record holds up (its size fits a chunk and its copy of its size
//! matches, its timestamp is from 1990 to 2100, and its BinXML is a template instance whose
//! values end where it does). Records in a carved chunk's slack are not lone records: they are
//! the chunk's, for `ParserSettings::recover_records`. The records of a carved chunk past a
//! byte of it that can't be read, up to its free space, are lone records: the virtual file
//! reads zeros there. Its slack past such a byte is not recovered: the virtual file has zeros
//! for it, and its stale records are not lone records. A record with a byte in it that can't be
//! read is no lone record either. Exact copies are dropped, and so is a record that a carved
//! chunk holds as it is.
//!
//! A record's names and template are in its chunk, so each lone record's template is looked
//! for, from the most to the least certain source:
//!
//! 1. its own definition: the first record that uses a template in a chunk defines it right
//!    after its template instance. Its GUID must start with the template ID that the instance
//!    names, and the names it refers to elsewhere in the chunk are read where the chunk was
//!    (the definition's place in the source says where the chunk started), each one only when
//!    its stored hash is that of its name;
//! 2. the definition that its chunk held where the instance says, when another lone record
//!    with that definition shows where the chunk started and this record lies in it;
//! 3. a template with the same GUID (when 1 or 2 gave it), or else the same template ID (the
//!    first 4 bytes of the GUID), whose substitutions take values of the record's types: from
//!    a carved chunk, from another lone record, from the WEVT cache
//!    ([`CarveOptions::wevt_cache`]), or from a template manifest that the source holds (see
//!    [Template manifests](#template-manifests)), in that order. A template GUID comes from
//!    the provider's manifest, so other logs and other chunks of the same log hold the same
//!    templates. The WEVT cache comes before the manifests in the source because the user
//!    chose it, and its manifests were read whole and checked;
//! 4. if none of these has it, a template made up from the record's values, which names
//!    nothing that was lost (see [`TemplateOrigin::MadeUp`]). The record still comes out, with
//!    its record ID, timestamp and values.
//!
//! Template instances in the record's BinXML values (the `EventData` or `UserData` of many
//! events) are looked for the same way. [`CarvedEvtx::lone_records`] says where each lone
//! record is and where each of its templates came from.
//!
//! The lone records are written into chunks of their own, with their templates and names,
//! which the virtual file holds after the carved chunks. The header of such a chunk names an ID
//! range that the parser never starts a log at. The parser reads from the oldest carved chunk
//! to the end of the virtual file, then from its start: so the lone records come out after the
//! records of the last carved chunk, and before those of the carved chunks that precede the
//! oldest one, if any (the source holds a log that wrapped around, or several logs). Their
//! output is that of any record: all output formats and settings work on them.
//!
//! A lone record whose BinXML can't be read token by token, a BinXML value in it included, is
//! left out, logged and counted in [`CarvedEvtx::lone_records_left_out`]: its bytes name
//! things by where they were in its lost chunk, so that written as they are into another chunk
//! they could render as something else.
//!
//! The lone records and their chunks are not held in memory. Of each record, [`CarvedEvtx`]
//! keeps where it is, a hash of its bytes and the templates found for it (with its
//! [`LoneRecord`], a few hundred bytes), and it keeps each template found once, and the
//! 512-byte header of each chunk. It writes a chunk of lone records from the source when the
//! parser reads it, and keeps the last one written; a read of a chunk's header alone is
//! answered from the header kept. A record that can't be read from the source again, or
//! whose bytes there are no longer the ones found (the source changed), is left out of its
//! chunk and logged, and [`CarvedEvtx::lone_records_left_out`] counts it. The chunk keeps the
//! layout and header it was planned with: the record's bytes are zeros, so that the parser
//! reports it as a record it can't read, but for the names and template definitions that the
//! records after it use. Its events CRC32 then no longer checks out.
//!
//! # Template manifests
//!
//! Windows keeps the templates of each event provider in the `WEVT_TEMPLATE` resource of the
//! provider's DLL or EXE: a template manifest, which starts with `CRIM`. A disk image that holds
//! event logs often holds those binaries too. So while it looks for lone records, the scan also
//! looks for manifests, unless [`CarveOptions::template_manifests`] says not to, and lone
//! records find templates in them (by GUID, or by template ID and value types, as above), with
//! nothing for the user to supply. [`TemplateOrigin::Manifest`] says that a template came
//! from one, and [`CarvedEvtx::template_manifests`] lists them.
//!
//! - A `CRIM` magic is a manifest when its header holds up: a version from 1 to 15, 1 to 1024
//!   providers, a size that holds their descriptors, and a `WEVT` provider where the first
//!   descriptor says. Noise rarely passes; each magic costs a few reads of bytes in memory.
//! - Its templates are listed while the block of the source that holds it is in memory, on
//!   the thread that searches the block for lone records: its providers, their template
//!   tables, and each `TEMP` template definition in them, with its GUID and where it is. A
//!   manifest that runs past the end of the block (the scan reads 8 MiB at a time) is read
//!   from the source once the scan is done, up to 16 MiB of it, one at a time and as many
//!   bytes in all as the source has at most. A template is read from the source again when a
//!   lone record needs it. So the memory it takes is a few dozen bytes for each template
//!   listed: at most 4 with each GUID (a template GUID is the same in each copy of a
//!   provider) and 2^20 in all, of at most 2^16 manifests; and one manifest that ran past its
//!   block, while it is listed.
//! - A manifest is read leniently: a part of it that does not hold up (the DLL is fragmented,
//!   or overwritten in part) is passed over, and the rest is still read. A `TEMP` is listed
//!   only when the source holds all of it, as its size says, and its BinXML ends as a
//!   template does, with its root element closed and the end-of-stream token. So a template
//!   cut short, or with zeros over its end, is not taken for one with fewer elements, and
//!   copies of it that do not read do not take the place of one that does. That check
//!   applies to the templates of the WEVT cache too.
//! - Each `CRIM` magic whose header holds up is read, also one inside a manifest found before
//!   it: what a crafted or damaged manifest says about its size does not hide the manifests
//!   after it. Reading a manifest takes a step for each descriptor and template (of each
//!   provider, the first 64 element descriptors), and at most a step for each 4 of its bytes;
//!   the manifests of a block of the scan take at most a step for each 4 bytes of the block.
//!   When the steps run out, a warning says which manifests were not read whole.
//! - A manifest that lists no template is left out of [`CarvedEvtx::template_manifests`].
//! - Each kind of source keeps its own 4 templates with each GUID to try, so templates of
//!   lone records or carved chunks that can't be read do not keep out those of the manifests.
//! - The bytes that carved chunks hold are not searched, nor the NTFS-compressed data that
//!   chunks are decoded from. A binary that NTFS compressed (or that Windows compressed with
//!   WOF/XPRESS, as it does many system files) is not decoded: its manifest is not found.
//!
//! # Logs that NTFS compressed
//!
//! Windows often keeps `winevt\Logs` compressed. A compressed log is on disk as LZNT1 data, not
//! as chunks, but the 8 bytes of each chunk's magic are still there as they are, at the start of
//! an LZNT1 sub-block. When the 2 or 3 bytes before a magic are the start of a sub-block, the
//! chunk is decoded from there, and is then carved like any other: it is deduplicated with the
//! rest, cut short where the source ends, and parsed, with its slack. Each such chunk is decoded
//! when it is found, and again when the parser reads it: its first 4 KiB alone when the parser
//! reads its header, and then all of it. So memory does not grow with the number of chunks.
//! [`CarvedEvtx::chunks`] says which chunks were decoded, from where.
//!
//! NTFS compresses a file in units of 16 clusters, so a chunk is in 2 to 9 of them, depending on
//! the cluster size (512 bytes to 4 KiB). The units are taken to follow each other on disk, each
//! from the first cluster after the data of the one before, as NTFS writes a file that is not
//! fragmented. Each cluster size, with each place the clusters can start at in the source (at a
//! 512-byte sector), is tried until the chunk's events CRC32 matches. A unit whose data ends on
//! a cluster boundary is followed by two zeros there when ntfs-3g wrote it, and maybe not when
//! Windows did: when such zeros are met, both readings are tried.
//!
//! - A chunk whose records end in the first compression unit of more than one cluster size,
//!   which decode them the same (in its first 4 KiB with any), keeps only what they all decode,
//!   and its cluster size is not known (see [`CompressedChunk::cluster_size`]).
//! - The bytes before a raw chunk can look like the start of a sub-block by chance. Of the chunk
//!   decoded and the chunk as it is, the one whose events CRC32 matches is kept, then the one
//!   with more bytes of whole records (a record is whole with its magic, its size at both ends,
//!   a time stamp that reads and an ID in the chunk's range). When neither is ahead, the raw
//!   one is kept if it has records that hold up past its first 4 KiB, and else the decoded one:
//!   those 4 KiB are a sub-block stored as it is, and LZNT1 data follows them.
//! - Once a chunk's events CRC32 matches, the chunk magics in the data it was decoded from are
//!   not looked at: they are its data.
//! - The source bytes that a compressed chunk decodes from are not searched for lone records:
//!   the records of a decoded chunk are the chunk's. A decoded chunk is a source of templates
//!   for lone records as a raw one is, read from it decoded.
//! - A crafted source could have a chunk header that holds up every few hundred bytes, each
//!   decoded in up to 30 ways. What all chunks decode to is limited to 64 MiB, and 32 bytes for
//!   each byte of the source, so that the time a carve takes grows with the source and no
//!   faster. A volume of compressed logs takes about 2 bytes for each of its own; past the
//!   limit, a chunk keeps only its first 4 KiB.
//!
//! What is not handled:
//!
//! - A chunk whose file is fragmented where the chunk is: its units do not follow each other.
//!   It keeps its records up to the fragment's end, unless the rest is found (see
//!   [Chunks split across fragments](#chunks-split-across-fragments)).
//! - A chunk whose events CRC32 does not match with any cluster size (it is damaged, or was
//!   being written) keeps the part up to the last of its records that is whole (its magic, its
//!   size at both ends, an ID in the chunk's range), without its slack.
//! - A log whose 4 KiB file header is not where an EVTX file has it, so that its chunks do not
//!   start 4 KiB into a compression unit.
//! - A chunk whose first 4 KiB were stored as they are, because they did not compress, and its
//!   unit with them: then there is no LZNT1 data before the magic, and the chunk is carved as a
//!   raw chunk, whose bytes after its first unit are not its own.
//! - Lone records in compressed data. They are looked for in the source as it is, so the
//!   records of a compressed chunk that could not be decoded, or of the part of one past what
//!   was kept, are not found.
//!
//! # Chunks split across fragments
//!
//! A log on a volume is often fragmented, and a chunk can start in one run of clusters and go
//! on in another, anywhere in the source. The scan carves such a chunk up to the break: a cut
//! chunk, whose events CRC32 does not match and whose records stop before its free space. Once
//! the scan is done, the rest of each cut chunk is looked for, by the record ID and the place
//! in the chunk of the record that comes after the break: among the lone records for a chunk
//! stored as it is, and among the starts of compression units for a compressed one. The next
//! chunk of the log, which starts with the record ID after the chunk's last, also says where
//! the file goes on.
//!
//! A chunk put together this way is kept only when its events CRC32 matches the bytes put
//! together, or, for a chunk whose flags say that it has no CRC32, when its records follow
//! each other from its header to its free space with record IDs that count up by one. A chunk
//! whose events CRC32 is wrong for another reason (a log that was not closed) is not put
//! together: a piece that fits its records could be another chunk's. When nothing proves a
//! join, the cut chunk is carved as it would be without this search.
//!
//! [`CarvedChunk::reassembled`] says which chunks were put together, and
//! [`CarvedEvtx::chunk_extents`] where the bytes of each chunk are. A chunk put together is
//! kept up to its free space, without its slack. Its cut copies are dropped, and so are the
//! lone records in its pieces: they come out once, from the chunk.
//!
//! The search uses what the decoding budget above leaves, and a few dozen joins for each cut
//! chunk, so its time grows with the source. Each chunk is in at most 8 pieces, and each piece
//! starts at a cluster boundary of the chunk. A chunk stored as it is is put together from the
//! lone record after each break, so only with lone records on
//! ([`CarveOptions::lone_records`]) and when that record holds up alone, or from the next
//! chunk of the log when the break cuts its last record, which needs no lone records. A
//! compressed chunk is put together only when a unit after the break holds LZNT1 data, or the
//! next chunk of the log follows it.
//!
//! [`EvtxParser`]: crate::EvtxParser
//!
//! # Example
//!
//! ```no_run
//! use evtx::EvtxParser;
//! use evtx::carve::CarvedEvtx;
//! use std::fs::File;
//!
//! let carved = CarvedEvtx::new(File::open("unallocated.bin")?)?;
//! for (number, offset) in carved.chunk_offsets().iter().enumerate() {
//!     eprintln!("chunk {number} was carved at offset {offset}");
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

use self::compressed::Layout;
use self::lznt1::{Clusters, SUB_BLOCK_SIZE};
use self::stored::Stored;
use crate::checksum_ieee;
use crate::evtx_chunk::{
    EVTX_CHUNK_HEADER_SIZE, EvtxChunkHeader, Verdict, chunk_header_crc, verdict, verdict_after_crc,
};
use crate::evtx_parser::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE};
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC};
use crate::utils::bytes;

mod compressed;
mod fragments;
mod lone;
mod lznt1;
pub(crate) mod manifests;
pub(crate) mod portable;
mod stored;

/// Calls `f` with each chunk of each sample log that starts with the chunk magic.
#[cfg(test)]
fn sample_chunks(mut f: impl FnMut(&[u8])) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/samples");
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "evtx") {
            continue;
        }
        let log = std::fs::read(&path).unwrap();
        let chunks = log.get(EVTX_FILE_HEADER_SIZE..).unwrap_or_default();
        for chunk in chunks.chunks_exact(EVTX_CHUNK_SIZE) {
            if chunk.starts_with(b"ElfChnk\0") {
                f(chunk);
            }
        }
    }
}

use lone::{FoundRecord, LoneSearch};
pub use lone::{LoneRecord, TemplateOrigin};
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
/// It reads each chunk from the source when the parser asks for it, so the source is only held
/// open, not copied. A chunk that the source holds only part of, because the source ends or the
/// next chunk carved starts within its 64 KiB, reads as zeros from the first of its records that
/// the source doesn't hold whole: the rest of that record isn't there.
///
/// Where the source can't be read (a bad sector), the scan goes on past it, and
/// [`unreadable_bytes`](Self::unreadable_bytes) says how much was given up. A chunk with such
/// a hole in it ends there, like one that the source holds only part of.
///
/// A chunk of a log that NTFS compressed is decoded from the source when the parser reads it
/// (see the [module docs](self#logs-that-ntfs-compressed)), and the last one decoded is kept.
/// A read of its first 4 KiB, where its header is, decodes only those.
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
}

/// A chunk that [`CarvedEvtx`] found: where, and how it was stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CarvedChunk {
    /// Where it starts in the source: its magic, or the LZNT1 data that holds it.
    pub offset: u64,
    /// How it was stored, when it was decoded from NTFS-compressed data: see
    /// [`CarvedEvtx::compressed_chunk`].
    pub compressed: Option<CompressedChunk>,
    /// Whether it was put together from more than one piece of the source, because the file
    /// it was in is fragmented where it is: see [`CarvedEvtx::chunk_extents`] for where they
    /// are.
    pub reassembled: bool,
}

/// Where a chunk that [`CarvedEvtx`] found in NTFS-compressed data is, and how it was stored.
///
/// NTFS stores a compressed file in compression units of 16 clusters, each as LZNT1 data or,
/// when it does not compress, as it is. A carved chunk decodes from compression units that
/// follow each other on disk, or, when it was put together from pieces of the source (see
/// [`CarvedChunk::reassembled`]), from the bytes of those pieces one after the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompressedChunk {
    /// Where its LZNT1 data starts in the source: at the sub-block that holds the start of the
    /// chunk. This is also its entry in [`CarvedEvtx::chunk_offsets`].
    pub offset: u64,
    /// How many bytes of LZNT1 data the part of the chunk that was decoded takes, in its
    /// extents (see [`CarvedEvtx::chunk_extents`]) one after the other. The extents can hold a
    /// few bytes more: the header after the last unit, which decoding looks at to tell where
    /// that unit ends.
    pub compressed_len: u64,
    /// The cluster size of the volume that it was on, in bytes: 512, 1024, 2048 or 4096. `None`
    /// when the chunk does not show it:
    ///
    /// - Its records end within the first compression unit of more than one cluster size,
    ///   which decode them the same: within its first 4 KiB with any of them, and within its
    ///   first 12 KiB with 1, 2 and 4 KiB clusters, or 28 KiB with 2 and 4 KiB clusters. Then
    ///   only what all of them decode is read: the first 4, 12 or 28 KiB.
    /// - None of its records past its first 4 KiB holds up with any cluster size: the chunk is
    ///   damaged there. Then only its first 4 KiB are read.
    /// - The source had used up the decoding that it is allowed (see [the module](crate::carve))
    ///   before any cluster size was tried. Then only its first 4 KiB are read.
    ///
    /// The rest of the chunk is zeros.
    pub cluster_size: Option<u32>,
}

/// What [`CarvedEvtx::with_options`] carves, and with what.
///
/// # Example
///
/// ```no_run
/// use evtx::carve::{CarveOptions, CarvedEvtx};
/// use std::fs::File;
///
/// // Chunks only, as evtx 0.16 carved.
/// let options = CarveOptions::new().lone_records(false);
/// let carved = CarvedEvtx::with_options(File::open("unallocated.bin")?, options)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone)]
pub struct CarveOptions {
    lone_records: bool,
    template_manifests: bool,
    #[cfg(feature = "wevt_templates")]
    wevt_cache: Option<std::sync::Arc<crate::wevt_templates::WevtCache>>,
}

impl Default for CarveOptions {
    fn default() -> Self {
        CarveOptions {
            lone_records: true,
            template_manifests: true,
            #[cfg(feature = "wevt_templates")]
            wevt_cache: None,
        }
    }
}

impl CarveOptions {
    /// The defaults: chunks and lone records, with the template manifests that the source
    /// holds and without a WEVT cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether to look for lone records (see the [module docs](self)). On by default.
    pub fn lone_records(mut self, lone_records: bool) -> Self {
        self.lone_records = lone_records;
        self
    }

    /// Whether to look for template manifests (the `WEVT_TEMPLATE` resources of event
    /// providers' DLLs and EXEs) in the source, and find the templates of lone records in
    /// them, after the WEVT cache (see the [module docs](self#template-manifests)). On by
    /// default. Only lone records use them: without [`lone_records`](Self::lone_records), they
    /// are not looked for.
    ///
    /// ```no_run
    /// use evtx::carve::{CarveOptions, CarvedEvtx};
    /// use std::fs::File;
    ///
    /// let options = CarveOptions::new().template_manifests(false);
    /// let carved = CarvedEvtx::with_options(File::open("disk.img")?, options)?;
    /// assert!(carved.template_manifests().is_empty());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn template_manifests(mut self, template_manifests: bool) -> Self {
        self.template_manifests = template_manifests;
        self
    }

    /// A WEVT cache to find the templates of lone records in, after the source (see the
    /// [module docs](self)). This is for lone records only: for the records of carved chunks,
    /// give the cache to the parser (`ParserSettings::wevt_cache`).
    #[cfg(feature = "wevt_templates")]
    pub fn wevt_cache(
        mut self,
        cache: Option<std::sync::Arc<crate::wevt_templates::WevtCache>>,
    ) -> Self {
        self.wevt_cache = cache;
        self
    }
}

impl<R: Read + Seek> CarvedEvtx<R> {
    /// Scans all of `source` for chunks.
    ///
    /// Fails when nothing of the source can be read: it is not a file, or it is gone. A read
    /// error that leaves some of it readable is not an error, see
    /// [`unreadable_bytes`](Self::unreadable_bytes).
    pub fn new(source: R) -> io::Result<Self> {
        Self::with_options(source, CarveOptions::default())
    }

    /// Scans all of `source` for chunks, and for lone records unless `options` says not to.
    /// Fails as [`new`](Self::new) does.
    pub fn with_options(mut source: R, options: CarveOptions) -> io::Result<Self> {
        let source_len = source.seek(SeekFrom::End(0))?;
        let scan = |source: &mut R, lone: Option<&mut LoneSearch<'_, '_>>| {
            find_chunks(source, source_len, lone)
        };
        let ((mut found, after), lone_found) = if !options.lone_records {
            (scan(&mut source, None)?, lone::LoneFound::default())
        } else if cfg!(feature = "multithreading") {
            std::thread::scope(|threads| {
                let mut lone = LoneSearch::new(Some(threads), options.template_manifests);
                let found = scan(&mut source, Some(&mut lone))?;
                io::Result::Ok((found, lone.finish()))
            })?
        } else {
            let mut lone = LoneSearch::new(None, options.template_manifests);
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
        let header = file_header(chunks.len() + lone.len(), next_record_id, true);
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

    /// The records found outside every carved chunk, in the order found, and where each one's
    /// template came from (see the [module docs](self)). The virtual file holds them in chunks
    /// of their own, after the carved ones: chunk `chunk_offsets().len()` and on (see the
    /// [module docs](self#lone-records)).
    pub fn lone_records(&self) -> &[LoneRecord] {
        &self.lone.records
    }

    /// The template manifests found in the source, in order: the `WEVT_TEMPLATE` resources of
    /// event providers' DLLs and EXEs, which lone records find templates in (see the [module
    /// docs](self#template-manifests)). Empty when they were not looked for
    /// ([`CarveOptions::template_manifests`], [`CarveOptions::lone_records`]).
    ///
    /// ```no_run
    /// use evtx::carve::CarvedEvtx;
    /// use std::fs::File;
    ///
    /// let carved = CarvedEvtx::new(File::open("disk.img")?)?;
    /// for manifest in carved.template_manifests() {
    ///     eprintln!(
    ///         "{} templates in the manifest at offset {}",
    ///         manifest.templates, manifest.offset
    ///     );
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn template_manifests(&self) -> &[CarvedManifest] {
        &self.manifests
    }

    /// How many lone records were found but are not in the virtual file, besides those too
    /// large for a chunk ([`LoneRecord::is_rendered`]): they could not be read again from the
    /// source, their bytes changed there since the scan, or their BinXML could not be read.
    ///
    /// A lone chunk is written from the source when it is read, and a record left out then is
    /// counted then. So this is exact once all of the virtual file has been read, as it has
    /// once a parser has given all of its records. Before that, it counts those left out so
    /// far. A record left out when its chunk is written is still in
    /// [`lone_records`](Self::lone_records), with its chunk.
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
    /// let left_out = carved.lone_records_left_out();
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn lone_records_left_out(&self) -> u64 {
        self.lone.left_out()
    }

    /// Writes the records of the carve as EVTX files, one for each log (see
    /// [`evtx::rebuild`](crate::rebuild)). `settings` say which records to take, as they say
    /// which the parser gives: with `recover_records`, those in the chunks' slack too, and with
    /// `validate_checksums`, none of a chunk whose CRC32s do not match.
    ///
    /// It reads the virtual file twice: [`lone_records_left_out`](Self::lone_records_left_out)
    /// is exact afterwards.
    ///
    /// ```no_run
    /// use evtx::ParserSettings;
    /// use evtx::carve::CarvedEvtx;
    /// use evtx::rebuild::DirectorySink;
    /// use std::fs::File;
    ///
    /// let mut carved = CarvedEvtx::new(File::open("disk.img")?)?;
    /// let report = carved.rebuild(&ParserSettings::new(), &mut DirectorySink::new("logs")?)?;
    /// eprintln!("{} logs", report.logs.len());
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn rebuild<S: crate::rebuild::LogSink>(
        &mut self,
        settings: &crate::ParserSettings,
        sink: &mut S,
    ) -> Result<crate::rebuild::RebuildReport, crate::rebuild::RebuildError> {
        use crate::rebuild::RecordSource;
        let sources: Vec<RecordSource> = self
            .chunks
            .iter()
            .map(|chunk| match chunk.stored.layout() {
                None => RecordSource::Chunk,
                Some(_) => RecordSource::CompressedChunk,
            })
            .collect();
        // The chunks after the carved ones hold the records found outside them.
        let source_of = move |chunk: u64| {
            usize::try_from(chunk)
                .ok()
                .and_then(|chunk| sources.get(chunk).copied())
                .unwrap_or(RecordSource::LoneRecord)
        };
        crate::rebuild::rebuild_with(self, settings, &source_of, sink)
    }

    /// How many bytes of the source the scan did not search, because they could not be read.
    /// Zero for a source that reads without errors. That is each 4 KiB page with a byte that
    /// can't be read, and up to as much again after a run of them. After 1 GiB in a row with
    /// nothing readable, the scan stops, and the rest of the source is counted here.
    pub fn unreadable_bytes(&self) -> u64 {
        self.unreadable
    }

    /// Where in the source each chunk was found, by chunk number: errors about chunk `n` of
    /// the virtual file are about the chunk at `chunk_offsets()[n]`.
    pub fn chunk_offsets(&self) -> &[u64] {
        &self.offsets
    }

    /// Each carved chunk, by chunk number: where it was found, and how it was stored. As in
    /// [`chunk_offsets`](Self::chunk_offsets), the chunks of lone records, which follow the
    /// carved chunks in the virtual file, are not listed (see
    /// [`lone_records`](Self::lone_records)).
    ///
    /// ```no_run
    /// use evtx::carve::CarvedEvtx;
    /// use std::fs::File;
    ///
    /// let carved = CarvedEvtx::new(File::open("disk.img")?)?;
    /// for (number, chunk) in carved.chunks().enumerate() {
    ///     match chunk.compressed {
    ///         Some(compressed) => eprintln!(
    ///             "chunk {number}: {} compressed bytes at {}, clusters of {:?} bytes",
    ///             compressed.compressed_len, chunk.offset, compressed.cluster_size
    ///         ),
    ///         None => eprintln!("chunk {number}: at {}", chunk.offset),
    ///     }
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn chunks(&self) -> impl ExactSizeIterator<Item = CarvedChunk> + '_ {
        (0..self.offsets.len()).map(|n| CarvedChunk {
            offset: self.offsets[n],
            compressed: self.compressed_chunk(n),
            reassembled: self.chunks[n].stored.extents().len() > 1,
        })
    }

    /// Where the bytes of chunk `n` of the virtual file are in the source, in order: the
    /// chunk's own bytes for a chunk stored as it is, its LZNT1 data for a compressed one. One
    /// range for a chunk that the source holds in one place, more for one put together from
    /// pieces of the source (see [`CarvedChunk::reassembled`] and the
    /// [module docs](self#chunks-split-across-fragments)). `None` for a number past the last
    /// chunk.
    ///
    /// ```no_run
    /// use evtx::carve::CarvedEvtx;
    /// use std::fs::File;
    ///
    /// let carved = CarvedEvtx::new(File::open("disk.img")?)?;
    /// for n in 0..carved.chunk_offsets().len() {
    ///     let extents = carved.chunk_extents(n).unwrap();
    ///     if extents.len() > 1 {
    ///         eprintln!("chunk {n} was put together from {extents:?}");
    ///     }
    /// }
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn chunk_extents(&self, n: usize) -> Option<&[Range<u64>]> {
        Some(self.chunks.get(n)?.stored.extents())
    }

    /// Whether chunk `n` of the virtual file was decoded from NTFS-compressed data, and if so
    /// from where. `None` for a chunk that is in the source as it is, and for a number past the
    /// last chunk. [`chunks`](Self::chunks) gives this for each chunk.
    pub fn compressed_chunk(&self, n: usize) -> Option<CompressedChunk> {
        let stored = &self.chunks.get(n)?.stored;
        let layout = stored.layout()?;
        Some(CompressedChunk {
            offset: self.offsets[n],
            compressed_len: layout.input_len as u64,
            cluster_size: layout.units.map(|units| units.clusters.size),
        })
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
        let Carved { held, stored } = &self.chunks[index];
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
                    let chunk = self
                        .lone
                        .write_chunk(&mut self.source, self.source_len, lone);
                    self.lone_chunk = Some((lone, chunk));
                }
                let chunk = &self.lone_chunk.as_ref().expect("just written").1;
                buf[..n].copy_from_slice(&chunk[within..within + n]);
                self.position += n as u64;
                return Ok(n);
            }
            let Carved { held, stored } = &self.chunks[index];
            // The part of the chunk that the source has, then zeros.
            let available = held.saturating_sub(within).min(n);
            if available > 0 {
                if stored.layout().is_none() {
                    let range = within..within + available;
                    stored.read_raw(&mut self.source, *held, range, &mut buf[..available])?;
                } else {
                    let chunk = self.decompressed(index, within + available)?;
                    buf[..available].copy_from_slice(&chunk[within..within + available]);
                }
            }
            buf[available..n].fill(0);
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
        Entry {
            carved: Carved { held, stored },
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
    fn finish(self) -> (Vec<Carved>, Vec<lone::CarvedChunk>) {
        let kept: Vec<Entry> = self
            .entries
            .into_iter()
            .filter(|entry| !entry.dropped)
            .collect();
        let tables = kept
            .iter()
            .map(|entry| lone::CarvedChunk {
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
) -> io::Result<(Found, fragments::AfterScan)> {
    let finder = memchr::memmem::Finder::new(CHUNK_MAGIC);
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

        for at in finder
            .find_iter(&searched[context..])
            .map(|at| context + at)
        {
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
            let next_hole = found.holes.partition_point(|hole| hole.end <= offset);
            let hole = found
                .holes
                .get(next_hole)
                .map_or(u64::MAX, |hole| hole.start);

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
            let before = &searched[at.saturating_sub(compressed::BEFORE_MAGIC)..at];
            let lznt1 = compressed::sub_block_before(before).and_then(|back| {
                let start = offset - back as u64;
                let input = &searched[at - back..];
                let len = input.len().min(compressed::MAX_INPUT_LEN);
                let len = len.min(hole.saturating_sub(start) as usize);
                let chunk = compressed::decode_chunk(
                    &input[..len],
                    start,
                    &mut clusters,
                    &mut budget,
                    &mut decoded,
                )?;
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

/// A file header for `chunk_count` chunks: the oldest chunk is the first. A log of carved chunks
/// is marked `dirty`, since it wasn't closed.
pub(crate) fn file_header(chunk_count: usize, next_record_id: u64, dirty: bool) -> Vec<u8> {
    let mut file_header = vec![0u8; EVTX_FILE_HEADER_SIZE];
    file_header[..8].copy_from_slice(b"ElfFile\0");
    let last_chunk = chunk_count.saturating_sub(1) as u64;
    file_header[16..24].copy_from_slice(&last_chunk.to_le_bytes());
    file_header[24..32].copy_from_slice(&next_record_id.to_le_bytes());
    file_header[32..36].copy_from_slice(&128u32.to_le_bytes());
    file_header[36..38].copy_from_slice(&1u16.to_le_bytes());
    file_header[38..40].copy_from_slice(&3u16.to_le_bytes());
    file_header[40..42].copy_from_slice(&(EVTX_FILE_HEADER_SIZE as u16).to_le_bytes());
    // The parser counts the chunks from the file size, past what fits here.
    let chunk_count = u16::try_from(chunk_count).unwrap_or(u16::MAX);
    file_header[42..44].copy_from_slice(&chunk_count.to_le_bytes());
    // DIRTY.
    file_header[120..124].copy_from_slice(&u32::from(dirty).to_le_bytes());
    let checksum = checksum_ieee(&file_header[..120]);
    file_header[124..128].copy_from_slice(&checksum.to_le_bytes());
    file_header
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EvtxParser, ParserSettings};
    use std::collections::BTreeSet;
    use std::io::Cursor;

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
            let chunks_only = CarveOptions::new().lone_records(false);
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
            let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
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

        let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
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

        let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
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

        let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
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

        let carved = CarvedEvtx::new(Cursor::new(image.clone())).unwrap();
        assert_eq!(carved.chunk_offsets(), [0, 4096]);
        // Records 1 and 2 are whole in the first 4 KiB. The first chunk doesn't read the
        // second one's bytes as its own: its string table would point into them.
        for recover in [false, true] {
            let carved = CarvedEvtx::new(Cursor::new(image.clone())).unwrap();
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

        let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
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
            let carved = CarvedEvtx::new(Cursor::new(image.clone())).unwrap();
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

        let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
        assert_eq!(carved.chunk_offsets(), [0, 8192]);
    }

    #[test]
    fn a_chunk_header_cut_short_is_not_an_error() {
        let log = include_bytes!("../samples/security.evtx");
        let image = log[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 300].to_vec();
        let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
        assert!(carved.chunk_offsets().is_empty());
    }

    #[test]
    fn a_source_without_chunks_is_an_empty_log() {
        let carved = CarvedEvtx::new(Cursor::new(vec![0u8; 10_000])).unwrap();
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
        let (mut found, mut after) = find_chunks(&mut source, len, None).unwrap();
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
