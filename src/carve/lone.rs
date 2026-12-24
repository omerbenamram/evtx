//! Records found outside every carved chunk: lone records (see the [carve module
//! docs](super#lone-records)). This finds them while the source is scanned, finds their
//! templates, and writes them into chunks of their own with [`ChunkWriter`].
//!
//! # What a lone record is
//!
//! Each record magic outside the carved chunks whose record holds up: its size fits a chunk
//! and its copy of its size matches, its timestamp is from 1990 to 2100, and its BinXML is a
//! template instance whose values end where it does. Records in a carved chunk's slack are not
//! lone records: they are the chunk's, for `ParserSettings::recover_records`. The records of a
//! carved chunk past a byte of it that can't be read, up to its free space, are lone records:
//! the virtual file reads zeros there. Its slack past such a byte is not recovered. A record
//! with a byte in it that can't be read is not a lone record either. Exact copies are dropped, and
//! so is a record that a carved chunk holds as it is.
//!
//! # Finding templates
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
//!    (`CarveOptions::wevt_cache`), or from a template manifest that the source holds (see
//!    [`super::manifests`]), in that order. A template GUID comes from the provider's
//!    manifest, so other logs and other chunks of the same log hold the same templates. The
//!    WEVT cache comes before the manifests in the source because the user chose it, and its
//!    manifests were read whole and checked;
//! 4. if none of these has it, a template made up from the record's values, which names
//!    nothing that was lost (`LoneTemplate::Synthetic`). The record still comes out, with
//!    its record ID, timestamp and values.
//!
//! Template instances in the record's BinXML values (the `EventData` or `UserData` of many
//! events) are looked for the same way. `CarvedEvtx::lone_records` says where each lone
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
//! left out, logged and counted in `CarvedEvtx::lone_record_losses`: its bytes name
//! things by where they were in its lost chunk, so that written as they are into another chunk
//! they could render as something else. So is a lone record that does not fit in a chunk with
//! the templates that it needs.
//!
//! The lone records and their chunks are not held in memory. Of each record, `CarvedEvtx`
//! keeps where it is, a hash of its bytes and the templates found for it (with its
//! `LoneRecord`, a few hundred bytes), and it keeps each template found once, and the
//! 512-byte header of each chunk. It writes a chunk of lone records from the source when the
//! parser reads it, and keeps the last one written; a read of a chunk's header alone is
//! answered from the header kept. A record that can't be read from the source again, or
//! whose bytes there are no longer the ones found (the source changed), is left out of its
//! chunk and logged, and `CarvedEvtx::lone_record_losses` counts it. The chunk keeps the
//! layout and header it was planned with: the record's bytes are zeros, so that the parser
//! reports it as a record it can't read, but for the names and template definitions that the
//! records after it use. Its events CRC32 then no longer checks out.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::sync::Arc;

use super::Carved;
use super::manifests::{
    BlockManifest, MANIFEST_MAGIC, ManifestScan, ManifestTemplate, find_manifests, read_template,
};
use crate::Guid;
use crate::binxml::tokens::{ends_stream, single_instance_offset, token};
use crate::evtx_chunk::{EVTX_CHUNK_HEADER_SIZE, EvtxChunkHeader};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{
    EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC, RecordHeader, Timestamp, record_header,
};
use crate::rewrite::{
    ChunkWriter, Fail, Footprint, Names, Packed, RecordToWrite, Request, Space, Template,
    TemplateIndex, TemplateSet, Templates, Tok, instance_layout, made_up_template,
    read_chunk_template, read_definition_body, read_stream, read_wevt_template,
};
use crate::utils::bytes;
use crate::utils::windows::filetime_to_timestamp;

/// The largest record a chunk can hold.
const MAX_RECORD_SIZE: usize = EVTX_CHUNK_SIZE - EVTX_CHUNK_HEADER_SIZE;
/// The timestamps a lone record may have: from 1990 to 2100. Noise that looks like a record
/// rarely has one.
const FILETIMES: std::ops::Range<u64> = 122_756_256_000_000_000..157_469_184_000_000_000;
/// How many 64 KiB buffers of the source are kept while finding templates.
const WINDOWS_KEPT: usize = 8;
/// How many templates with one template ID and different GUIDs are tried for an instance.
const MAX_GUIDS_TRIED: usize = 16;

/// The template that the carve used for a template instance in a lone record.
///
/// See the [carve module docs](super#lone-records) for the order in which the places are tried.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoneTemplate {
    /// The definition that the instance points to was read.
    Defined(DefinitionSite),
    /// The definition could not be read, and a template from elsewhere matched the instance.
    Matched {
        /// Where the template came from.
        origin: TemplateOrigin,
        /// How it was matched to the instance.
        matched_by: MatchedBy,
    },
    /// No template was found. The carve built a placeholder template from the instance's
    /// values; element and attribute names are not recovered:
    ///
    /// ```xml
    /// <Event>
    ///   <UnknownTemplate TemplateId="0x8c7a5b3e">
    ///     <Value0 Type="UInt16">4</Value0>
    ///     <Value1 Type="UnicodeString">text</Value1>
    ///   </UnknownTemplate>
    /// </Event>
    /// ```
    ///
    /// Each value of the instance becomes one `Value<n>` element, in order, named with its
    /// value type as a manifest names it (`UnicodeString`, `UInt32`, `HexInt64`, `Sid`,
    /// `BinXml`, and `...Array` for arrays). An array value repeats its element once for each
    /// item. `TemplateId` is the template ID that the instance names: the first 4 bytes of the
    /// lost template's GUID.
    Synthetic,
}

impl LoneTemplate {
    /// Returns `true` if no template was found and a placeholder was built from the values.
    pub fn is_synthetic(&self) -> bool {
        matches!(self, LoneTemplate::Synthetic)
    }
}

impl fmt::Display for LoneTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoneTemplate::Defined(site) => write!(f, "{site}"),
            LoneTemplate::Matched {
                origin,
                matched_by: MatchedBy::Guid,
            } => write!(f, "{origin}, matched by GUID"),
            LoneTemplate::Matched {
                origin,
                matched_by: MatchedBy::IdAndValueTypes,
            } => write!(f, "{origin}, matched by template ID and value types"),
            LoneTemplate::Synthetic => write!(f, "not found, values only"),
        }
    }
}

/// Where the definition that a template instance points to was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DefinitionSite {
    /// In the lone record itself, right after its template instance.
    InRecord,
    /// In another lone record of the same lost chunk.
    LostChunk {
        /// The source offset of the definition.
        offset: u64,
    },
    /// In a carved chunk that ends before the record: a byte that could not be read cut the
    /// chunk short, and the record is one of its own.
    CarvedChunk {
        /// The source offset of the chunk.
        offset: u64,
    },
}

impl fmt::Display for DefinitionSite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DefinitionSite::InRecord => write!(f, "defined in the record"),
            DefinitionSite::LostChunk { offset } => {
                write!(f, "defined in its lost chunk at offset {offset}")
            }
            DefinitionSite::CarvedChunk { offset } => {
                write!(f, "defined in the chunk carved at offset {offset}")
            }
        }
    }
}

/// Where a template that matched a template instance came from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TemplateOrigin {
    /// A carved chunk.
    CarvedChunk {
        /// The source offset of the chunk.
        offset: u64,
    },
    /// A lone record of another lost chunk, which holds the template's definition.
    LoneRecord {
        /// The source offset of the definition.
        offset: u64,
    },
    /// The WEVT cache given in [`CarveOptions::wevt_cache`](super::CarveOptions::wevt_cache).
    WevtCache {
        /// The template's GUID.
        guid: Guid,
    },
    /// A template manifest in the source (see [`CarvedManifest`](super::CarvedManifest)).
    Manifest {
        /// The source offset of the manifest.
        offset: u64,
        /// The template's GUID.
        guid: Guid,
    },
}

impl fmt::Display for TemplateOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateOrigin::CarvedChunk { offset } => {
                write!(f, "from the chunk carved at offset {offset}")
            }
            TemplateOrigin::LoneRecord { offset } => {
                write!(f, "from the lone record definition at offset {offset}")
            }
            TemplateOrigin::WevtCache { guid } => write!(f, "from the WEVT cache ({guid})"),
            TemplateOrigin::Manifest { offset, guid } => {
                write!(f, "from the template manifest at offset {offset} ({guid})")
            }
        }
    }
}

/// How a template from elsewhere was matched to a template instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum MatchedBy {
    /// The template has the GUID that the instance's definition names. The definition was
    /// found, but only its GUID could be read.
    Guid,
    /// The template's ID (the first 4 bytes of its GUID) is the one that the instance names,
    /// and its substitutions take the instance's value types. The instance does not contain
    /// the full GUID, so another provider's template with the same ID and value types would
    /// match as well.
    IdAndValueTypes,
}

/// A record that the carve found outside every carved chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoneRecord {
    /// The source offset of the record.
    pub offset: u64,
    /// The record's size, as declared in its header.
    pub size: u32,
    /// The record's event record ID, from its header.
    pub event_record_id: u64,
    /// The record's timestamp, from its header.
    pub timestamp: Timestamp,
    /// The chunk of the virtual file that contains the record, or `None` if the record does
    /// not fit in a chunk with its templates and names. The record can still be left out of
    /// its chunk when the chunk is read: see [`LoneRecordLosses`].
    pub chunk: Option<u64>,
    /// The template of the record's template instance.
    pub template: LoneTemplate,
    /// The templates of the template instances in the record's BinXML values, in order. Most
    /// records have none.
    pub nested_templates: Vec<LoneTemplate>,
}

impl LoneRecord {
    /// Returns `true` if the template of the record's instance, or of one in its values, is
    /// [synthetic](LoneTemplate::Synthetic), so that some of its values come out without their
    /// names.
    pub fn has_synthetic_template(&self) -> bool {
        std::iter::once(&self.template)
            .chain(&self.nested_templates)
            .any(LoneTemplate::is_synthetic)
    }
}

/// The number of lone records that the carve found but lost: the virtual file does not
/// contain them. Each record is counted once, by the reason it was lost, whether the carve
/// left it out when planning its chunk or when writing it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct LoneRecordLosses {
    /// Records that do not fit in a chunk with their templates and names. They are listed in
    /// [`CarvedEvtx::lone_records`](super::CarvedEvtx::lone_records) with no chunk. These are
    /// known when the scan ends.
    pub too_large: u64,
    /// Records that could not be read from the source again.
    pub unreadable: u64,
    /// Records whose bytes in the source changed after the scan.
    pub changed: u64,
    /// Records whose BinXML could not be read token by token.
    pub unparsable: u64,
}

impl LoneRecordLosses {
    /// Returns the number of records lost, for all reasons.
    pub fn total(&self) -> u64 {
        self.too_large + self.unreadable + self.changed + self.unparsable
    }

    /// Counts `count` records lost for `loss`.
    pub(crate) fn add(&mut self, loss: LoneLoss, count: u64) {
        *match loss {
            LoneLoss::TooLarge => &mut self.too_large,
            LoneLoss::Unreadable => &mut self.unreadable,
            LoneLoss::Changed => &mut self.changed,
            LoneLoss::Unparsable => &mut self.unparsable,
        } += count;
    }

    /// The number of records lost for each reason.
    pub(crate) fn by_reason(&self) -> [(LoneLoss, u64); 4] {
        [
            (LoneLoss::TooLarge, self.too_large),
            (LoneLoss::Unreadable, self.unreadable),
            (LoneLoss::Changed, self.changed),
            (LoneLoss::Unparsable, self.unparsable),
        ]
    }
}

impl std::ops::AddAssign for LoneRecordLosses {
    fn add_assign(&mut self, other: Self) {
        for (loss, count) in other.by_reason() {
            self.add(loss, count);
        }
    }
}

/// Why a lone record was left out of the virtual file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoneLoss {
    /// It does not fit in a chunk with its templates and names.
    TooLarge,
    /// It can't be read from the source again.
    Unreadable,
    /// Its bytes, or the bytes it was read with, changed in the source since the scan.
    Changed,
    /// Its BinXML can't be read.
    Unparsable,
}

impl LoneLoss {
    /// Logs that the lone record at `offset` is left out for this reason.
    fn warn(self, offset: u64) {
        match self {
            LoneLoss::TooLarge => log::warn!(
                "carving: the lone record at offset {offset} does not fit in a chunk with its \
                 template"
            ),
            LoneLoss::Unreadable => log::warn!(
                "carving: the lone record at offset {offset} could not be read again, and is left \
                 out"
            ),
            LoneLoss::Changed => log::warn!(
                "carving: the lone record at offset {offset} changed in the source since it was \
                 found, and is left out"
            ),
            LoneLoss::Unparsable => log::warn!(
                "carving: the BinXML of the lone record at offset {offset} could not be read, \
                 and it is left out"
            ),
        }
    }
}

/// The size of the record at the start of `bytes` (its magic), if it looks like a lone record:
/// its size is one a chunk can hold, the source holds it and its copy of its size, its
/// timestamp is from 1990 to 2100, and its BinXML is one template instance whose values end
/// where the record does.
pub(super) fn lone_record_len(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(EVTX_RECORD_MAGIC) {
        return None;
    }
    let header = record_header(bytes, 0)?;
    let size = header.size as usize;
    if !(EVTX_RECORD_HEADER_SIZE + 4 + 5..=MAX_RECORD_SIZE).contains(&size) {
        return None;
    }
    if bytes::read_u32_le(bytes, size - 4)? as usize != size {
        return None;
    }
    if !FILETIMES.contains(&header.filetime) {
        return None;
    }
    let body = &bytes[EVTX_RECORD_HEADER_SIZE..size - 4];
    let at = single_instance_offset(body)?;
    let layout = instance_layout(Space::Loose(body), at, body.len()).ok()?;
    ends_stream(body, layout.end)?.then_some(size)
}

/// A lone record found in the source: where, what its header says, and what tells it from
/// other records. Its bytes are read again when they are needed, so that they are not held.
#[derive(Debug)]
pub(super) struct FoundRecord {
    offset: u64,
    header: RecordHeader,
    key: RecordKey,
    /// The template definitions it holds, in its values too, that can be in a chunk.
    definitions: Vec<LoneDefinition>,
}

/// A template definition that a lone record holds: where its chunk started (`base`), its offset
/// there, and its GUID.
#[derive(Debug, Clone, Copy)]
struct LoneDefinition {
    base: u64,
    def_offset: u32,
    guid: [u8; 16],
}

impl FoundRecord {
    /// The lone record at `offset`, whose bytes are `bytes`.
    fn new(offset: u64, bytes: &[u8]) -> Option<Self> {
        Some(FoundRecord {
            offset,
            header: record_header(bytes, 0)?,
            key: RecordKey::of(bytes),
            definitions: lone_definitions(offset, bytes),
        })
    }

    fn len(&self) -> usize {
        self.key.len
    }

    /// Where it is in the source.
    pub(super) fn offset(&self) -> u64 {
        self.offset
    }

    /// Its record ID.
    pub(super) fn event_record_id(&self) -> u64 {
        self.header.event_record_id
    }
}

/// The template definitions that the lone record at `offset`, whose bytes are `bytes`, holds,
/// in its values too.
fn lone_definitions(offset: u64, bytes: &[u8]) -> Vec<LoneDefinition> {
    let mut found = Vec::new();
    let mut at = EVTX_RECORD_HEADER_SIZE;
    while let Some(hit) = memchr::memchr(token::TEMPLATE_INSTANCE, &bytes[at..]) {
        let token = at + hit;
        at = token + 1;
        // Token, unknown byte, template ID, definition offset; then the definition: next
        // offset, GUID.
        let (Some(id), Some(def_offset), Some(guid)) = (
            bytes::read_u32_le(bytes, token + 2),
            bytes::read_u32_le(bytes, token + 6),
            bytes::read_array::<16>(bytes, token + 14),
        ) else {
            continue;
        };
        if template_id(&guid) != id {
            continue;
        }
        let position = offset + token as u64 + 10;
        if let Some(base) = lost_chunk_base(position, def_offset) {
            found.push(LoneDefinition {
                base,
                def_offset,
                guid,
            });
        }
    }
    found
}

/// Looks for lone records while the source is scanned for chunks.
#[derive(Default)]
struct LoneScan {
    found: Vec<FoundRecord>,
    /// The bytes of the source that carved chunks, copies included, hold: each chunk from its
    /// start to its end, merged where they overlap, in order.
    covered: Vec<Range<u64>>,
    /// The bytes of the source that could not be read, in order.
    holes: Vec<Range<u64>>,
    /// Where the search goes on.
    from: u64,
    /// The template manifests found, when they are looked for.
    manifests: Option<ManifestScan>,
}

impl LoneScan {
    /// Whether to look for template manifests in the next block.
    fn wants_manifests(&self) -> bool {
        self.manifests
            .as_ref()
            .is_some_and(ManifestScan::wants_more)
    }

    /// A chunk holds the bytes of `range`.
    fn chunk_at(&mut self, range: Range<u64>) {
        if range.is_empty() {
            return;
        }
        // Most ranges come after the last one, but a chunk with a hole gives two.
        let first = self
            .covered
            .partition_point(|chunk| chunk.end < range.start);
        let mut merged = range;
        let mut last = first;
        while let Some(chunk) = self.covered.get(last)
            && chunk.start <= merged.end
        {
            merged = merged.start.min(chunk.start)..merged.end.max(chunk.end);
            last += 1;
        }
        self.covered.splice(first..last, [merged]);
    }

    /// Whether a byte of `range` could not be read.
    fn in_hole(&self, range: Range<u64>) -> bool {
        let after = self.holes.partition_point(|hole| hole.end <= range.start);
        self.holes
            .get(after)
            .is_some_and(|hole| hole.start < range.end)
    }

    /// Where in `block`, the bytes of the source at `start`, to look for lone records: from
    /// where the last block's search ended, up to where each record found has 64 KiB after it
    /// in the block, or to its end (`at_end`); without the bytes that chunks hold.
    fn gaps(&self, start: u64, len: usize, at_end: bool) -> Vec<Range<u64>> {
        let end = if at_end {
            start + len as u64
        } else {
            start + len.saturating_sub(EVTX_CHUNK_SIZE - 1) as u64
        };
        let mut at = self.from.max(start).min(end);
        let mut gaps = Vec::new();
        let first = self.covered.partition_point(|chunk| chunk.end <= at);
        for chunk in &self.covered[first..] {
            if chunk.start >= end {
                break;
            }
            if chunk.start > at {
                gaps.push(at..chunk.start);
            }
            at = at.max(chunk.end);
        }
        if at < end {
            gaps.push(at..end);
        }
        gaps
    }

    /// Takes the lone records among the record magics `hits` of `block` (the bytes of the
    /// source at `start`), which are in `gaps` and searched up to `until`.
    fn take(&mut self, block: &[u8], start: u64, until: u64, hits: Hits) {
        if let Some(scan) = &mut self.manifests {
            scan.take(block, start, hits.manifests);
        }
        let hits = hits.records;
        let mut at = self.from;
        for offset in hits {
            if offset < at {
                continue;
            }
            let bytes = &block[(offset - start) as usize..];
            // A record with a hole in it reads as zeros there, and can't be read again.
            if let Some(len) = lone_record_len(bytes)
                && !self.in_hole(offset..offset + len as u64)
                && let Some(found) = FoundRecord::new(offset, &bytes[..len])
            {
                self.found.push(found);
                at = offset + len as u64;
            }
        }
        self.from = at.max(until);
    }
}

/// What the search of a block found: where the record magics are, and the template
/// manifests whose start holds up, in order.
struct Hits {
    records: Vec<u64>,
    manifests: Vec<BlockManifest>,
}

/// Where `magic` is in `gaps` of `block` (the bytes of the source at `start`), in order.
fn find_in_gaps<'b>(
    block: &'b [u8],
    start: u64,
    gaps: &'b [Range<u64>],
    magic: &'b [u8],
) -> impl Iterator<Item = u64> + 'b {
    gaps.iter().flat_map(move |gap| {
        let from = (gap.start - start) as usize;
        // A magic that starts in the gap may end after it.
        let until = ((gap.end - start) as usize + magic.len() - 1).min(block.len());
        memchr::memmem::find_iter(&block[from..until], magic)
            .map(move |hit| gap.start + hit as u64)
            .filter(move |&offset| offset < gap.end)
    })
}

/// Where the record magics in the first `len` bytes of `block` (the bytes of the source at
/// `start`) are, within `gaps`; and the template manifests there, listed from all of `block`,
/// when `manifests` says to look for them. `at_end` says that the block ends where the source
/// does.
fn find_magic(
    block: &[u8],
    len: usize,
    start: u64,
    gaps: &[Range<u64>],
    manifests: bool,
    at_end: bool,
) -> Hits {
    let records = find_in_gaps(&block[..len], start, gaps, EVTX_RECORD_MAGIC).collect();
    let manifests = if manifests {
        let hits = find_in_gaps(&block[..len], start, gaps, MANIFEST_MAGIC);
        find_manifests(block, start, at_end, hits)
    } else {
        Vec::new()
    };
    Hits { records, manifests }
}

/// A block of the source being searched for record magics on a thread of its own.
struct Job<'scope> {
    block: Arc<Vec<u8>>,
    /// Where in the source it starts.
    start: u64,
    /// How much of it is searched, and how much of it was read.
    len: usize,
    block_len: usize,
    at_end: bool,
    gaps: Vec<Range<u64>>,
    thread: std::thread::ScopedJoinHandle<'scope, Hits>,
}

/// What [`LoneSearch`] found: the lone records, and the template manifests so far.
#[derive(Default)]
pub(super) struct LoneFound {
    pub(super) records: Vec<FoundRecord>,
    pub(super) manifests: ManifestScan,
}

/// Searches each block of the source for lone records once the scan for chunks is done with it.
///
/// That search costs about as much as the search for chunks. With threads, each block is
/// searched on a thread of its own while the next block is read, which is most of what the scan
/// costs, and so costs little more time.
pub(super) struct LoneSearch<'scope, 'env> {
    scan: LoneScan,
    /// Where the threads start. `None` for a search without threads, and once the system has
    /// refused one.
    scope: Option<&'scope std::thread::Scope<'scope, 'env>>,
    /// The block being searched on a thread.
    job: Option<Job<'scope>>,
}

impl<'scope, 'env> LoneSearch<'scope, 'env> {
    /// A search on threads of `scope`, or on the calling thread without one. It looks for
    /// template manifests too when `manifests` says to.
    pub(super) fn new(
        scope: Option<&'scope std::thread::Scope<'scope, 'env>>,
        manifests: bool,
    ) -> Self {
        LoneSearch {
            scan: LoneScan {
                manifests: manifests.then(ManifestScan::default),
                ..LoneScan::default()
            },
            scope,
            job: None,
        }
    }

    /// A chunk holds the bytes of the source in `range`: from its start to the end of its 64
    /// KiB, or to the first byte of them that can't be read, if that is before. The chunks
    /// must come in the order of their starts.
    pub(super) fn chunk_at(&mut self, range: Range<u64>) {
        self.scan.chunk_at(range);
    }

    /// The bytes of the source in `holes` could not be read. They must come in order.
    pub(super) fn holes_at(&mut self, holes: &[Range<u64>]) {
        self.scan.holes.extend_from_slice(holes);
    }

    /// Takes the block that the scan for chunks is done with: its first `len` bytes are the
    /// source at `start`, and its first `block_len` bytes are what was read. Gives the buffer
    /// to read the next block into, with the last `carried` bytes of this one at its start.
    /// The chunks that start in the block must have been seen.
    pub(super) fn hand_off(
        &mut self,
        block: Vec<u8>,
        start: u64,
        len: usize,
        at_end: bool,
        block_len: usize,
        carried: usize,
    ) -> Vec<u8> {
        let Some(scope) = self.scope else {
            let gaps = self.scan.gaps(start, len, at_end);
            self.search_here(&block[..block_len], start, len, &gaps, at_end);
            let mut block = block;
            block.copy_within(block_len - carried..block_len, 0);
            return block;
        };
        // The block before is taken first: a lone record found in it can reach into this one,
        // and its bytes are not searched again, as they are not without threads.
        let mut next = self.wait().unwrap_or_else(|| vec![0; block.len()]);
        let gaps = self.scan.gaps(start, len, at_end);
        next[..carried].copy_from_slice(&block[block_len - carried..block_len]);
        let block = Arc::new(block);
        let manifests = self.scan.wants_manifests();
        let search = {
            let (block, gaps) = (Arc::clone(&block), gaps.clone());
            move || find_magic(&block[..block_len], len, start, &gaps, manifests, at_end)
        };
        // `Scope::spawn` panics when the system refuses the thread.
        match std::thread::Builder::new().spawn_scoped(scope, search) {
            Ok(thread) => {
                self.job = Some(Job {
                    block,
                    start,
                    len,
                    block_len,
                    at_end,
                    gaps,
                    thread,
                });
            }
            Err(err) => {
                log::warn!(
                    "carving: the system gave no thread for the search for lone records \
                     ({err}), which goes on without one"
                );
                self.scope = None;
                self.search_here(&block[..block_len], start, len, &gaps, at_end);
            }
        }
        next
    }

    /// Takes the lone records of the block being searched on a thread, if there is one, and
    /// gives its buffer back.
    fn wait(&mut self) -> Option<Vec<u8>> {
        let job = self.job.take()?;
        let hits = job.thread.join().unwrap_or_else(|_| {
            log::warn!(
                "carving: the search for lone records failed on its thread at offset {}, and \
                 is done here",
                job.start
            );
            find_magic(
                &job.block[..job.block_len],
                job.len,
                job.start,
                &job.gaps,
                self.scan.wants_manifests(),
                job.at_end,
            )
        });
        // Past what was read, the buffer holds a block before it.
        self.take(&job.block[..job.block_len], job.start, &job.gaps, hits);
        // The thread is done with it.
        Arc::try_unwrap(job.block).ok()
    }

    /// Searches `block` on the calling thread and takes its lone records.
    fn search_here(
        &mut self,
        block: &[u8],
        start: u64,
        len: usize,
        gaps: &[Range<u64>],
        at_end: bool,
    ) {
        let manifests = self.scan.wants_manifests();
        let hits = find_magic(block, len, start, gaps, manifests, at_end);
        self.take(block, start, gaps, hits);
    }

    fn take(&mut self, block: &[u8], start: u64, gaps: &[Range<u64>], hits: Hits) {
        let until = gaps.last().map_or(self.scan.from, |gap| gap.end);
        self.scan.take(block, start, until, hits);
    }

    /// The lone records and the template manifests found, once the last block is searched.
    pub(super) fn finish(mut self) -> LoneFound {
        self.wait();
        LoneFound {
            records: self.scan.found,
            manifests: self.scan.manifests.unwrap_or_default(),
        }
    }
}

/// Tells a record's bytes from another's without keeping them: their length, CRC32 and
/// SipHash. Two different records with the same key would need both hashes to collide at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct RecordKey {
    pub(crate) len: usize,
    crc: u32,
    hash: u64,
}

impl RecordKey {
    pub(crate) fn of(bytes: &[u8]) -> Self {
        use std::hash::{Hash, Hasher};
        // Its keys are fixed, so the same bytes give the same hash every time.
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        RecordKey {
            len: bytes.len(),
            crc: crate::checksum_ieee(bytes),
            hash: hasher.finish(),
        }
    }
}

/// A template that may be the one an instance needs.
#[derive(Clone)]
enum Candidate {
    /// In the carved chunk with this index.
    Carved { chunk: usize, def_offset: u32 },
    /// In the lost chunk that started at `base`.
    Lost { base: u64, def_offset: u32 },
    /// In the WEVT cache, under this key.
    Wevt { key: String, guid: Guid },
    /// In a template manifest that the source holds: this one of [`Sources::manifests`].
    Manifest(usize),
}

/// How many templates with one GUID are kept to try: the first that can be read is the one
/// used.
pub(super) const CANDIDATES_KEPT: usize = 4;

/// The templates with one GUID that may be used, and the first of them that could be read,
/// once that is known.
struct Group {
    candidates: Vec<Candidate>,
    found: Option<Option<(usize, TemplateOrigin)>>,
}

/// A template ID: the first 4 bytes of a template's GUID.
fn template_id(guid: &[u8; 16]) -> u32 {
    u32::from_le_bytes([guid[0], guid[1], guid[2], guid[3]])
}

/// A carved chunk, as finding lone records' templates needs it.
#[derive(Debug)]
pub(super) struct KnownChunk {
    /// Where its bytes are, and how many of them it holds. Its templates are read from it as
    /// the virtual file holds it: decoded, or put together.
    pub(super) carved: Carved,
    /// The record IDs its header names.
    pub(super) ids: Option<RangeInclusive<u64>>,
    /// The offset and GUID of each template definition of its template table.
    pub(super) templates: Vec<(u32, [u8; 16])>,
}

/// Where to find lone records' templates.
pub(super) struct Sources<'o> {
    /// Each carved chunk, in the order of their starts.
    pub(super) carved: &'o [KnownChunk],
    pub(super) wevt_cache: Option<&'o crate::wevt_templates::WevtCache>,
    /// The templates of the template manifests that the source holds.
    pub(super) manifests: &'o [ManifestTemplate],
}

/// Reads the bytes of the source from `offset` up to `end` into a 64 KiB buffer, zeros after.
fn read_window<R: Read + Seek>(source: &mut R, offset: u64, end: u64) -> Vec<u8> {
    let mut window = vec![0u8; EVTX_CHUNK_SIZE];
    let len = end.saturating_sub(offset).min(EVTX_CHUNK_SIZE as u64) as usize;
    if len > 0 {
        // What can't be read stays zeros.
        let _ = super::read_or_zero(source, offset, &mut window[..len]);
    }
    window
}

/// A 64 KiB buffer that templates are read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Window {
    /// The bytes of the source from `offset` up to `end`.
    Source { offset: u64, end: u64 },
    /// A carved chunk, by its number among them, as the virtual file holds it.
    Carved(usize),
}

/// The 64 KiB of carved chunk `chunk`, as the virtual file holds them: zeros after its bytes,
/// and all zeros if they can't be read.
fn read_carved<R: Read + Seek>(source: &mut R, chunk: &KnownChunk) -> Vec<u8> {
    let Carved { held, stored } = &chunk.carved;
    let mut window = vec![0u8; EVTX_CHUNK_SIZE];
    if let Err(error) =
        stored.materialize(source, *held, EVTX_CHUNK_SIZE, &mut Vec::new(), &mut window)
    {
        log::warn!(
            "carving: the chunk at offset {} could not be read again: {error}",
            stored.offset()
        );
        window.fill(0);
    }
    window
}

/// The 64 KiB of the source where the lost chunk that started at `base` was.
fn read_lost_chunk<R: Read + Seek>(source: &mut R, source_len: u64, base: u64) -> Vec<u8> {
    let end = base.saturating_add(EVTX_CHUNK_SIZE as u64).min(source_len);
    read_window(source, base, end)
}

/// Read a complete record. A failed read must never compare equal to zero bytes.
fn read_at<R: Read + Seek>(source: &mut R, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    source.seek(SeekFrom::Start(offset))?;
    source.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// The bytes of the lone record `record`, if they can be read and are still what was found.
fn read_lone<R: Read + Seek>(source: &mut R, record: &FoundRecord) -> Result<Vec<u8>, LoneLoss> {
    let bytes = read_at(source, record.offset, record.len()).map_err(|err| {
        log::warn!(
            "carving: reading the lone record at offset {} again failed: {err}",
            record.offset
        );
        LoneLoss::Unreadable
    })?;
    if RecordKey::of(&bytes) != record.key {
        return Err(LoneLoss::Changed);
    }
    Ok(bytes)
}

/// The BinXML body of a record whose bytes are `bytes`.
fn record_body(bytes: &[u8]) -> &[u8] {
    &bytes[EVTX_RECORD_HEADER_SIZE..bytes.len() - 4]
}

/// Reads a lone record's BinXML: in its chunk, the 64 KiB at `base` of the source, when
/// `chunk` is given; on its own otherwise. Its templates are what `templates` finds.
fn read_lone_stream(
    record: &FoundRecord,
    body: &[u8],
    chunk: Option<(u64, &[u8])>,
    templates: &mut dyn Templates,
) -> Result<Vec<Tok>, Fail> {
    let mut tokens = match chunk {
        Some((base, chunk)) => {
            // Offsets in it say where things are.
            let from = (record.offset + EVTX_RECORD_HEADER_SIZE as u64 - base) as usize;
            let space = Space::Chunk(chunk);
            read_stream(space, from, from + body.len(), false, templates, 0)?
        }
        None => read_stream(Space::Loose(body), 0, body.len(), false, templates, 0)?,
    };
    // A record ends at the end of its stream, which some records leave out.
    if !matches!(tokens.last(), Some(Tok::Raw(raw)) if raw == &[token::EOF]) {
        tokens.push(Tok::Raw(vec![token::EOF]));
    }
    Ok(tokens)
}

/// What lone records add to the virtual file: their chunks, and where each record came from.
///
/// A chunk is written when it is read, from the records' bytes in the source and what was
/// found of their templates: only that is held, not the chunks. Each chunk's header is kept
/// from when the chunk was planned, so that it can be read without writing the chunk.
#[derive(Debug, Default)]
pub(super) struct LoneChunks {
    pub(super) records: Vec<LoneRecord>,
    /// The records of each chunk, in order.
    chunks: Vec<Vec<Planned>>,
    /// The header of each chunk.
    headers: Vec<Box<[u8]>>,
    /// The templates that the records use.
    templates: Vec<Template>,
    /// The records found but left out when the chunks were planned.
    planning_losses: LoneRecordLosses,
    /// The records left out of a chunk when it was written, by their source offset: a chunk
    /// can be written more than once.
    writing_losses: HashMap<u64, LoneLoss>,
}

/// A record for which the source supplies no chunk and the carve had to invent at least
/// one template. Only the original bytes can identify an exact copy in another input.
pub(crate) struct IsolatedRecord {
    pub(crate) id: u64,
    pub(crate) filetime: u64,
    pub(crate) chunk: u64,
    pub(crate) binxml_offset: u16,
    pub(crate) key: RecordKey,
    pub(crate) offset: u64,
    /// The templates the carve did find, in instance order, each hashed with the rebuild's key.
    templates: Vec<Option<u64>>,
}

impl IsolatedRecord {
    pub(crate) const MAX_INSTANCES: usize = 16;

    /// Every definition the carve recovered must agree with its counterpart.
    pub(crate) fn agrees_with(&self, templates: &[u64]) -> bool {
        self.templates.len() == templates.len()
            && self
                .templates
                .iter()
                .zip(templates)
                .all(|(&own, &other)| own.is_none_or(|hash| hash == other))
    }
}

impl<R: Read + Seek> super::CarvedEvtx<R> {
    /// Compare with the original bytes only for a possible copy. A read failure or a
    /// changed source leaves the lone record in the rebuild.
    pub(crate) fn matches_original(&mut self, offset: u64, bytes: &[u8]) -> bool {
        read_at(&mut self.source, offset, bytes.len()).is_ok_and(|original| original == bytes)
    }

    /// Offer the keys of isolated records without reading the source again. Never
    /// change the templates or the layout of the virtual file that the caller lent us.
    pub(crate) fn isolated_records(
        &self,
        key: &std::hash::RandomState,
        visit: &mut dyn FnMut(IsolatedRecord) -> bool,
    ) {
        use std::hash::BuildHasher;

        let mut records = self
            .lone
            .records
            .iter()
            .filter_map(|record| Some((record.chunk?, record)));
        for plans in &self.lone.chunks {
            let mut at = EVTX_CHUNK_HEADER_SIZE + EVTX_RECORD_HEADER_SIZE;
            for plan in plans {
                let Some((chunk, record)) = records.next() else {
                    return;
                };
                let binxml_offset = at as u16;
                at += plan.footprint.size as usize;
                // Its own chunk may hold a GUID even if the rest of the definition was lost.
                if plan.base.is_some()
                    || plan.templates.len() > IsolatedRecord::MAX_INSTANCES
                    || !record.has_synthetic_template()
                {
                    continue;
                }
                let templates = std::iter::once(&record.template)
                    .chain(&record.nested_templates)
                    .zip(&plan.templates)
                    .map(|(origin, &i)| {
                        (!origin.is_synthetic()).then(|| key.hash_one(&self.lone.templates[i]))
                    })
                    .collect();
                if !visit(IsolatedRecord {
                    id: record.event_record_id,
                    filetime: plan.record.header.filetime,
                    chunk,
                    binxml_offset,
                    key: plan.record.key,
                    offset: record.offset,
                    templates,
                }) {
                    return;
                }
            }
        }
    }
}

/// A lone record left out of its chunk when the chunk was written. Its bytes in the chunk are
/// zeros, but for the names and template definitions that the records after it use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeftOut {
    /// Where the record would start in the chunk.
    pub(crate) offset: u32,
    pub(crate) loss: LoneLoss,
}

/// A lone record as its chunk is written: where it is, and the templates found for it.
#[derive(Debug)]
struct Planned {
    record: FoundRecord,
    /// Where its lost chunk started, when it was read there.
    base: Option<u64>,
    /// The template of each of its template instances, in order.
    templates: Box<[usize]>,
    /// Where it goes in its chunk.
    footprint: Footprint,
}

/// Gives the templates that were found for a record before, in order.
struct Replay<'p> {
    templates: &'p [usize],
    next: usize,
    names: Names,
}

impl Templates for Replay<'_> {
    fn find(&mut self, _: &Request<'_>) -> Result<TemplateIndex, Fail> {
        // Fewer instances than before are caught after the read.
        let index = self.templates.get(self.next).copied();
        self.next += 1;
        index.ok_or("more template instances than when the record was found")
    }

    fn names(&mut self) -> &mut Names {
        &mut self.names
    }
}

impl LoneChunks {
    /// How many chunks the lone records take.
    pub(super) fn len(&self) -> usize {
        self.chunks.len()
    }

    /// The header of chunk `index`, which is what [`write_chunk`](Self::write_chunk) writes.
    pub(super) fn header(&self, index: usize) -> &[u8] {
        &self.headers[index]
    }

    /// The lone records found but left out of the chunks: when they were planned, and when
    /// the chunks written so far were written.
    pub(super) fn losses(&self) -> LoneRecordLosses {
        let mut losses = self.planning_losses;
        for &loss in self.writing_losses.values() {
            losses.add(loss, 1);
        }
        losses
    }

    /// The lone records left out when the chunks were planned.
    pub(super) fn planning_losses(&self) -> LoneRecordLosses {
        self.planning_losses
    }

    /// Writes chunk `index` from the records in `source`. A record that can no longer be read
    /// as it was found is left out (and logged): its bytes in the chunk are zeros, but for the
    /// names and template definitions that the records after it use. So the chunk is laid out
    /// as it was planned, and its header is the one planned. Returns the chunk and the records
    /// left out of it.
    pub(super) fn write_chunk<R: Read + Seek>(
        &mut self,
        source: &mut R,
        source_len: u64,
        index: usize,
    ) -> (Vec<u8>, Vec<LeftOut>) {
        let mut writer = ChunkWriter::new();
        let mut window: Option<(u64, Vec<u8>)> = None;
        let mut left_out = Vec::new();
        for planned in &self.chunks[index] {
            let templates = &self.templates;
            let record = &planned.record;
            let written = read_lone(source, record).and_then(|bytes| {
                let chunk = planned.base.map(|base| {
                    if window.as_ref().is_none_or(|(at, _)| *at != base) {
                        window = Some((base, read_lost_chunk(source, source_len, base)));
                    }
                    (base, &window.as_ref().expect("just read").1[..])
                });
                let mut replay = Replay {
                    templates: &planned.templates,
                    next: 0,
                    names: Names::checked(),
                };
                let tokens = read_lone_stream(record, record_body(&bytes), chunk, &mut replay)
                    .map_err(|_| LoneLoss::Changed)?;
                if replay.next != planned.templates.len() {
                    return Err(LoneLoss::Changed);
                }
                let header = &record.header;
                let to_write = RecordToWrite {
                    event_record_id: header.event_record_id,
                    filetime: header.filetime,
                    body: &tokens,
                };
                // Its names, from its lost chunk, can have changed too.
                writer
                    .add_as(&to_write, templates, &planned.footprint)
                    .then_some(())
                    .ok_or(LoneLoss::Changed)
            });
            if let Err(loss) = written {
                loss.warn(record.offset);
                left_out.push(LeftOut {
                    offset: writer.position() as u32,
                    loss,
                });
                self.writing_losses.entry(record.offset).or_insert(loss);
                writer.stand_in(&planned.footprint, templates);
            }
        }
        let mut chunk = writer.finish();
        // The same but for the events CRC32, when a record was left out: so the chunk no
        // longer checks out, as it no longer holds what it did.
        chunk[..EVTX_CHUNK_HEADER_SIZE].copy_from_slice(&self.headers[index]);
        (chunk, left_out)
    }
}

/// Finds the templates of the lone records `found` and lays them out in chunks. Their chunks
/// come after the carved chunks in the virtual file.
pub(super) fn build<R: Read + Seek>(
    source: &mut R,
    source_len: u64,
    found: Vec<FoundRecord>,
    sources: &Sources<'_>,
) -> LoneChunks {
    if found.is_empty() {
        return LoneChunks::default();
    }
    let mut resolver = Resolver {
        source,
        source_len,
        templates: TemplateSet::default(),
        carved: sources.carved,
        groups: Vec::new(),
        by_guid: HashMap::new(),
        by_id: HashMap::new(),
        windows: Vec::new(),
        lone_definitions: HashMap::new(),
        lost_templates: HashMap::new(),
        wevt_cache: sources.wevt_cache,
        manifests: sources.manifests,
        origins: Vec::new(),
        found: Vec::new(),
        base: None,
        names: Names::checked(),
    };
    let (records, lost) = resolver.index_lone_records(found);
    let records = resolver.index_carved_chunks(records);
    resolver.index_lost_candidates(lost);
    resolver.index_wevt_cache();
    resolver.index_manifests();

    let first_chunk = sources.carved.len() as u64;
    let mut out = LoneChunks::default();
    let mut writer = ChunkWriter::new();
    let mut planned = Vec::new();
    // The chunk planned so far is done: its header is kept.
    let end_chunk = |out: &mut LoneChunks, writer: ChunkWriter, planned: Vec<Planned>| {
        let chunk = writer.finish();
        out.headers.push(chunk[..EVTX_CHUNK_HEADER_SIZE].into());
        out.chunks.push(planned);
    };
    for record in records {
        let offset = record.offset;
        let read = read_lone(resolver.source, &record).and_then(|bytes| {
            resolver
                .read_record(&record, &bytes)
                .ok_or(LoneLoss::Unparsable)
        });
        let read = match read {
            Ok(read) => read,
            Err(loss) => {
                loss.warn(offset);
                out.planning_losses.add(loss, 1);
                continue;
            }
        };
        let header = record.header;
        let to_write = RecordToWrite {
            event_record_id: header.event_record_id,
            filetime: header.filetime,
            body: &read.tokens,
        };
        // Only to see where it fits: the chunk is written again when it is read.
        let footprint = loop {
            match writer.pack(&to_write, resolver.templates.as_slice()) {
                Packed::In(footprint) => break Some(footprint),
                Packed::TooLarge => break None,
                Packed::Full(full) => end_chunk(&mut out, full, std::mem::take(&mut planned)),
            }
        };
        let chunk = footprint
            .is_some()
            .then(|| first_chunk + out.chunks.len() as u64);
        if footprint.is_none() {
            LoneLoss::TooLarge.warn(offset);
            out.planning_losses.add(LoneLoss::TooLarge, 1);
        }
        let mut origins = read.origins.into_iter();
        out.records.push(LoneRecord {
            offset,
            size: header.size,
            event_record_id: header.event_record_id,
            timestamp: filetime_to_timestamp(header.filetime).unwrap_or_default(),
            chunk,
            template: origins.next().unwrap_or(LoneTemplate::Synthetic),
            nested_templates: origins.collect(),
        });
        if let Some(footprint) = footprint {
            planned.push(Planned {
                record,
                base: read.base,
                templates: read.templates.into(),
                footprint,
            });
        }
    }
    if !planned.is_empty() {
        end_chunk(&mut out, writer, planned);
    }
    // Only the templates are kept: the index of them goes with the resolver.
    out.templates = std::mem::take(&mut resolver.templates).into_vec();
    out
}

/// A lone record's BinXML with its templates found.
struct ReadRecord {
    tokens: Vec<Tok>,
    /// Where each template was found, and how it was matched, in order.
    origins: Vec<LoneTemplate>,
    /// Each template, in order.
    templates: Vec<usize>,
    /// Where its lost chunk started, when it was read there.
    base: Option<u64>,
}

struct Resolver<'s, R> {
    source: &'s mut R,
    source_len: u64,
    /// The templates found, which instances name by index.
    templates: TemplateSet,
    carved: &'s [KnownChunk],
    /// The templates that may be used, one group for each GUID.
    groups: Vec<Group>,
    by_guid: HashMap<[u8; 16], usize>,
    /// The groups by template ID (the first 4 bytes of their GUID), in the order to try them.
    by_id: HashMap<u32, Vec<usize>>,
    /// 64 KiB buffers of the source and of carved chunks, the last used last.
    windows: Vec<(Window, Rc<Vec<u8>>)>,
    /// Where the lost chunks started that lone records define templates in, by the template
    /// ID and definition offset, in order.
    lone_definitions: HashMap<(u32, u32), Vec<u64>>,
    /// The templates read in lost chunks, by where the chunk started and the definition
    /// offset, or `None` when the definition there could not be read.
    lost_templates: HashMap<(u64, u32), Option<usize>>,
    wevt_cache: Option<&'s crate::wevt_templates::WevtCache>,
    manifests: &'s [ManifestTemplate],
    /// Where the templates of the record being read came from, in order.
    origins: Vec<LoneTemplate>,
    /// The templates of the record being read, in order.
    found: Vec<usize>,
    /// Where the lost chunk of the record being read started, when that is known.
    base: Option<u64>,
    /// The names of the templates and records read.
    names: Names,
}

impl<R: Read + Seek> Resolver<'_, R> {
    /// The 64 KiB of the source at `offset`, up to `end`.
    fn window(&mut self, key: Window) -> Rc<Vec<u8>> {
        if let Some(i) = self.windows.iter().position(|(at, _)| *at == key) {
            let entry = self.windows.remove(i);
            self.windows.push(entry);
        } else {
            if self.windows.len() == WINDOWS_KEPT {
                self.windows.remove(0);
            }
            let window = match key {
                Window::Source { offset, end } => read_window(self.source, offset, end),
                Window::Carved(chunk) => read_carved(self.source, &self.carved[chunk]),
            };
            self.windows.push((key, Rc::new(window)));
        }
        Rc::clone(&self.windows.last().expect("just pushed").1)
    }

    fn lost_chunk(&mut self, base: u64) -> Rc<Vec<u8>> {
        let end = base
            .saturating_add(EVTX_CHUNK_SIZE as u64)
            .min(self.source_len);
        self.window(Window::Source { offset: base, end })
    }

    /// Leaves out the exact copies among `records`, and lists the template definitions that
    /// the others hold. Gives the records, and those definitions as candidates, to be added
    /// after the carved chunks' (see [`Resolver::index_lost_candidates`]).
    fn index_lone_records(
        &mut self,
        mut records: Vec<FoundRecord>,
    ) -> (Vec<FoundRecord>, Vec<([u8; 16], Candidate)>) {
        let mut seen = HashSet::new();
        records.retain(|record| {
            let new = seen.insert(record.key);
            if !new {
                log::debug!(
                    "carving: the lone record at offset {} is a copy",
                    record.offset
                );
            }
            new
        });
        let mut lost = Vec::new();
        for record in &records {
            for definition in &record.definitions {
                let id = template_id(&definition.guid);
                let (base, def_offset) = (definition.base, definition.def_offset);
                self.lone_definitions
                    .entry((id, def_offset))
                    .or_default()
                    .push(base);
                lost.push((definition.guid, Candidate::Lost { base, def_offset }));
            }
        }
        for bases in self.lone_definitions.values_mut() {
            bases.sort_unstable();
            bases.dedup();
        }
        (records, lost)
    }

    /// Adds the template definitions that lone records hold as candidates, after those of the
    /// carved chunks: a carved chunk holds its definition whole and checked, while a lost
    /// chunk's is read from where a lone record says its chunk started.
    fn index_lost_candidates(&mut self, lost: Vec<([u8; 16], Candidate)>) {
        for (guid, candidate) in lost {
            self.add_candidate(guid, candidate);
        }
    }

    /// Lists the templates of each carved chunk, and leaves out the lone records that are a
    /// record of one of them.
    fn index_carved_chunks(&mut self, mut records: Vec<FoundRecord>) -> Vec<FoundRecord> {
        let mut by_key: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for (i, record) in records.iter().enumerate() {
            let header = &record.header;
            by_key
                .entry((header.event_record_id, header.filetime))
                .or_default()
                .push(i);
        }
        let mut ids: Vec<u64> = records
            .iter()
            .map(|record| record.header.event_record_id)
            .collect();
        ids.sort_unstable();
        let mut copies = HashSet::new();
        for (index, chunk) in self.carved.iter().enumerate() {
            for &(def_offset, guid) in &chunk.templates {
                let candidate = Candidate::Carved {
                    chunk: index,
                    def_offset,
                };
                self.add_candidate(guid, candidate);
            }
            // Its records are read only if the range of record IDs it names holds the ID of a
            // lone record.
            let Some(range) = &chunk.ids else {
                continue;
            };
            let first = ids.partition_point(|id| id < range.start());
            if ids.get(first).is_none_or(|id| id > range.end()) {
                continue;
            }
            let data = read_carved(self.source, chunk);
            // The chunk's records, live and stale.
            let mut at = EVTX_CHUNK_HEADER_SIZE;
            while let Some(hit) = memchr::memmem::find(&data[at..], EVTX_RECORD_MAGIC) {
                let start = at + hit;
                at = start + 1;
                let Some(header) = record_header(&data, start) else {
                    continue;
                };
                let Some(same) = by_key.get(&(header.event_record_id, header.filetime)) else {
                    continue;
                };
                let end = start.saturating_add(header.size as usize);
                let Some(record) = data.get(start..end) else {
                    continue;
                };
                let key = RecordKey::of(record);
                copies.extend(
                    same.iter()
                        .filter(|&&i| records[i].key == key)
                        .map(|&i| records[i].offset),
                );
            }
        }
        records.retain(|record| {
            let copy = copies.contains(&record.offset);
            if copy {
                log::debug!(
                    "carving: the lone record at offset {} is a record of a carved chunk",
                    record.offset
                );
            }
            !copy
        });
        records
    }

    fn index_wevt_cache(&mut self) {
        let Some(cache) = self.wevt_cache else {
            return;
        };
        let mut guids: Vec<(&str, Guid)> = cache
            .template_guids()
            .filter_map(|key| Some((key, Guid::parse(key)?)))
            .collect();
        guids.sort_unstable_by_key(|&(_, guid)| guid);
        for (key, guid) in guids {
            let key = key.to_string();
            self.add_candidate(guid.to_bytes(), Candidate::Wevt { key, guid });
        }
    }

    /// Lists the templates of the template manifests that the source holds, after those of
    /// the WEVT cache: a cache that the user gives is the one they chose.
    fn index_manifests(&mut self) {
        for (index, template) in self.manifests.iter().enumerate() {
            self.add_candidate(template.guid, Candidate::Manifest(index));
        }
    }

    fn add_candidate(&mut self, guid: [u8; 16], candidate: Candidate) {
        let group = *self.by_guid.entry(guid).or_insert_with(|| {
            self.groups.push(Group {
                candidates: Vec::new(),
                found: None,
            });
            let group = self.groups.len() - 1;
            self.by_id
                .entry(template_id(&guid))
                .or_default()
                .push(group);
            group
        });
        // Each kind of source has its own room: candidates of one kind that can't be read
        // must not keep out those of the next.
        let candidates = &mut self.groups[group].candidates;
        let kind = std::mem::discriminant(&candidate);
        let same = candidates
            .iter()
            .filter(|kept| std::mem::discriminant(*kept) == kind)
            .count();
        if same < CANDIDATES_KEPT {
            candidates.push(candidate);
        }
    }

    /// The template of `group`: the first of its candidates that can be read.
    fn group_template(&mut self, group: usize) -> Option<(usize, TemplateOrigin)> {
        if let Some(found) = &self.groups[group].found {
            return found.clone();
        }
        let candidates = std::mem::take(&mut self.groups[group].candidates);
        let found = candidates.iter().find_map(|candidate| {
            let index = self.load(candidate)?;
            Some((index, self.origin(candidate)))
        });
        self.groups[group].found = Some(found.clone());
        found
    }

    /// Reads the template that `candidate` is.
    fn load(&mut self, candidate: &Candidate) -> Option<usize> {
        let template = match *candidate {
            Candidate::Carved { chunk, def_offset } => {
                let data = self.window(Window::Carved(chunk));
                read_chunk_template(&data, def_offset, &mut self.names)
            }
            Candidate::Lost { base, def_offset } => {
                let data = self.lost_chunk(base);
                read_chunk_template(&data, def_offset, &mut self.names)
            }
            Candidate::Wevt { ref key, guid } => self.wevt_template(key, guid),
            Candidate::Manifest(index) => self.manifest_template(index),
        };
        match template {
            Ok(template) => Some(self.templates.add(template)),
            Err(err) => {
                log::debug!("carving: a template could not be read: {err}");
                None
            }
        }
    }

    fn wevt_template(&mut self, key: &str, guid: Guid) -> Result<Template, Fail> {
        let cache = self.wevt_cache.ok_or("no WEVT cache")?;
        let fragment = cache.binxml_fragment(key).ok_or("not in the WEVT cache")?;
        read_wevt_template(guid.to_bytes(), fragment, &mut self.names)
    }

    fn manifest_template(&mut self, index: usize) -> Result<Template, Fail> {
        let template = self.manifests[index];
        let fragment = read_template(self.source, &template)
            .ok_or("the template is no longer in its manifest")?;
        read_wevt_template(template.guid, &fragment, &mut self.names)
    }

    /// Where `candidate` comes from.
    fn origin(&self, candidate: &Candidate) -> TemplateOrigin {
        match *candidate {
            Candidate::Carved { chunk, .. } => TemplateOrigin::CarvedChunk {
                offset: self.carved[chunk].carved.stored.offset(),
            },
            Candidate::Lost { base, def_offset } => TemplateOrigin::LoneRecord {
                offset: base + u64::from(def_offset),
            },
            Candidate::Wevt { guid, .. } => TemplateOrigin::WevtCache { guid },
            Candidate::Manifest(index) => {
                let template = &self.manifests[index];
                TemplateOrigin::Manifest {
                    offset: template.manifest_offset,
                    guid: Guid::from_bytes(template.guid),
                }
            }
        }
    }

    /// The BinXML of a lone record, whose bytes are `bytes`, with its templates found.
    fn read_record(&mut self, record: &FoundRecord, bytes: &[u8]) -> Option<ReadRecord> {
        let body = record_body(bytes);
        let mut tokens = None;
        let base = self.record_base(record, body);
        if let Some(base) = base {
            let chunk = self.lost_chunk(base);
            self.start_record(Some(base));
            tokens = read_lone_stream(record, body, Some((base, &chunk)), self)
                .inspect_err(|err| log::debug!("carving: lone record in its chunk: {err}"))
                .ok();
        }
        if tokens.is_none() {
            self.start_record(None);
            tokens = read_lone_stream(record, body, None, self)
                .inspect_err(|err| log::debug!("carving: lone record: {err}"))
                .ok();
        }
        Some(ReadRecord {
            tokens: tokens?,
            origins: std::mem::take(&mut self.origins),
            templates: std::mem::take(&mut self.found),
            base: self.base,
        })
    }

    /// Starts reading a record, in its lost chunk that started at `base` if given.
    fn start_record(&mut self, base: Option<u64>) {
        self.origins.clear();
        self.found.clear();
        self.base = base;
    }

    /// Where the lost chunk of `record` started: as its own template definition says; or the
    /// carved chunk that it lies in, past where that chunk's bytes end (a hole that can't be
    /// read cut the chunk short); or as the definition of another lone record says, one whose
    /// chunk this record lies in and that defines the template this record uses where this
    /// record says it is.
    fn record_base(&self, record: &FoundRecord, body: &[u8]) -> Option<u64> {
        let at = single_instance_offset(body)?;
        let layout = instance_layout(Space::Loose(body), at, body.len()).ok()?;
        let end = record.offset + record.len() as u64;
        let fits = |base: u64| {
            record.offset >= base + EVTX_CHUNK_HEADER_SIZE as u64
                && end <= base + EVTX_CHUNK_SIZE as u64
        };
        if layout.inline.is_some() {
            let position = record.offset + (EVTX_RECORD_HEADER_SIZE + layout.at) as u64;
            return lost_chunk_base(position, layout.def_offset).filter(|&base| fits(base));
        }
        let after = self
            .carved
            .partition_point(|chunk| chunk.carved.stored.offset() <= record.offset);
        // Only a chunk that the source holds as it is, in one piece, has its records where they
        // are in the source.
        if let Some(chunk) = after.checked_sub(1).map(|i| &self.carved[i])
            && chunk.carved.stored.is_plain()
            && fits(chunk.carved.stored.offset())
        {
            return Some(chunk.carved.stored.offset());
        }
        // The last chunk that starts before the definition, which is before the record.
        let bases = self
            .lone_definitions
            .get(&(layout.template_id, layout.def_offset))?;
        let latest = record
            .offset
            .checked_sub(u64::from(layout.def_offset) + 1)?
            .min(record.offset.checked_sub(EVTX_CHUNK_HEADER_SIZE as u64)?);
        let base = bases[..bases.partition_point(|&base| base <= latest)].last()?;
        fits(*base).then_some(*base)
    }

    /// The template defined at `def_offset` of the lost chunk `chunk`, which started at
    /// `base`, read once for all the records that use it.
    fn lost_chunk_template(&mut self, chunk: &[u8], base: u64, def_offset: u32) -> Option<usize> {
        if let Some(&known) = self.lost_templates.get(&(base, def_offset)) {
            return known;
        }
        let index = read_chunk_template(chunk, def_offset, &mut self.names)
            .inspect_err(|err| log::debug!("carving: a template in a lost chunk: {err}"))
            .ok()
            .map(|template| self.templates.add(template));
        self.lost_templates.insert((base, def_offset), index);
        index
    }

    /// The template for `request`, where it came from and how it was matched.
    fn find_template(&mut self, request: &Request<'_>) -> (TemplateIndex, LoneTemplate) {
        let id = request.template_id;
        let mut guid = None;
        // The instance's own definition.
        if let Some((own_guid, ref body)) = request.inline
            && template_id(&own_guid) == id
        {
            guid = Some(own_guid);
            match read_definition_body(request.space, body.start, body.end, &mut self.names) {
                Ok(body) => {
                    let index = self.templates.add(Template {
                        guid: own_guid,
                        body,
                    });
                    return (index, LoneTemplate::Defined(DefinitionSite::InRecord));
                }
                Err(err) => log::debug!("carving: a record's own template: {err}"),
            }
        }
        // Elsewhere in its lost chunk.
        if request.inline.is_none()
            && let Space::Chunk(chunk) = request.space
            && let Some(base) = self.base
            && let Some(found) = bytes::read_array::<16>(chunk, request.def_offset as usize + 4)
            && template_id(&found) == id
        {
            guid = Some(found);
            if let Some(index) = self.lost_chunk_template(chunk, base, request.def_offset) {
                // The chunk can be a carved one, cut short before this record.
                let carved = self
                    .carved
                    .binary_search_by_key(&base, |chunk| chunk.carved.stored.offset())
                    .is_ok();
                let site = if carved {
                    DefinitionSite::CarvedChunk { offset: base }
                } else {
                    let offset = base + u64::from(request.def_offset);
                    DefinitionSite::LostChunk { offset }
                };
                return (index, LoneTemplate::Defined(site));
            }
        }
        // The same GUID, or else the same ID, with substitutions that take the values.
        let matched_by = match guid {
            Some(_) => MatchedBy::Guid,
            None => MatchedBy::IdAndValueTypes,
        };
        let groups: Vec<usize> = match guid {
            Some(guid) => self.by_guid.get(&guid).copied().into_iter().collect(),
            // Crafted input can give one template ID many GUIDs; real logs give it one.
            None => self.by_id.get(&id).map_or_else(Vec::new, |groups| {
                groups.iter().copied().take(MAX_GUIDS_TRIED).collect()
            }),
        };
        for group in groups {
            if let Some((index, origin)) = self.group_template(group)
                && self.templates[index].fits(request.value_types)
            {
                return (index, LoneTemplate::Matched { origin, matched_by });
            }
        }
        let template = made_up_template(id, request.value_types);
        (self.templates.add(template), LoneTemplate::Synthetic)
    }
}

impl<R: Read + Seek> Templates for Resolver<'_, R> {
    fn find(&mut self, request: &Request<'_>) -> Result<TemplateIndex, Fail> {
        let (index, found) = self.find_template(request);
        self.origins.push(found);
        self.found.push(index);
        Ok(index)
    }

    fn names(&mut self) -> &mut Names {
        &mut self.names
    }
}

/// Where a chunk started whose template definition at `def_offset` is at `position` of the
/// source, if that can be a chunk's.
fn lost_chunk_base(position: u64, def_offset: u32) -> Option<u64> {
    let def_offset = def_offset as usize;
    let room = EVTX_CHUNK_HEADER_SIZE + EVTX_RECORD_HEADER_SIZE..EVTX_CHUNK_SIZE;
    room.contains(&def_offset)
        .then(|| position.checked_sub(def_offset as u64))
        .flatten()
}

/// The offsets and GUIDs of the template definitions in the template table of `chunk`, whose
/// header is `header`. Bytes past the chunk's end read as zeros.
pub(super) fn template_table(chunk: &[u8], header: &EvtxChunkHeader) -> Vec<(u32, [u8; 16])> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for &first in header.template_offsets() {
        let mut offset = first;
        while offset as usize >= EVTX_CHUNK_HEADER_SIZE
            && offset as usize <= EVTX_CHUNK_SIZE - 24
            && seen.insert(offset)
        {
            // Its link to the next definition, and its GUID.
            let at = offset as usize;
            found.push((offset, bytes::read_array(chunk, at + 4).unwrap_or([0; 16])));
            offset = bytes::read_u32_le(chunk, at).unwrap_or(0);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each template instance at the top of a record of the sample logs, with its chunk.
    fn sample_instances(mut f: impl FnMut(&[u8], &crate::rewrite::InstanceLayout)) {
        crate::rewrite::sample_chunks(|chunk| {
            let Ok(header) = EvtxChunkHeader::from_bytes(chunk) else {
                return;
            };
            let mut at = EVTX_CHUNK_HEADER_SIZE;
            while at + 24 < (header.free_space_offset as usize).min(chunk.len())
                && chunk[at..].starts_with(EVTX_RECORD_MAGIC)
            {
                let size = bytes::read_u32_le(chunk, at + 4).unwrap() as usize;
                if size < 28 || at + size > chunk.len() {
                    break;
                }
                let body = at + EVTX_RECORD_HEADER_SIZE..at + size - 4;
                let mut streams = vec![body];
                while let Some(stream) = streams.pop() {
                    let Some(o) = single_instance_offset(&chunk[stream.clone()]) else {
                        continue;
                    };
                    let Ok(layout) =
                        instance_layout(Space::Chunk(chunk), stream.start + o, stream.end)
                    else {
                        continue;
                    };
                    let mut value = layout.values_at;
                    for &(size, value_type, _) in &layout.descriptors {
                        if value_type == 0x21 {
                            streams.push(value..value + usize::from(size));
                        }
                        value += usize::from(size);
                    }
                    f(chunk, &layout);
                }
                at += size;
            }
        });
    }

    /// A lone record: one template instance, one value.
    fn crafted_lone_record() -> Vec<u8> {
        lone_record_with(0x08, &7u32.to_le_bytes())
    }

    /// A lone record: one template instance, whose one value has type `value_type`.
    fn lone_record_with(value_type: u8, value: &[u8]) -> Vec<u8> {
        let mut body = vec![0x0f, 0x01, 0x01, 0x00, token::TEMPLATE_INSTANCE, 0x01];
        body.extend_from_slice(&0x1234u32.to_le_bytes());
        body.extend_from_slice(&600u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&(value.len() as u16).to_le_bytes());
        body.extend_from_slice(&[value_type, 0]);
        body.extend_from_slice(value);
        body.push(token::EOF);
        let size = (EVTX_RECORD_HEADER_SIZE + body.len() + 4) as u32;
        let mut record = EVTX_RECORD_MAGIC.to_vec();
        record.extend_from_slice(&size.to_le_bytes());
        record.extend_from_slice(&1u64.to_le_bytes());
        record.extend_from_slice(&FILETIMES.start.to_le_bytes());
        record.extend(body);
        record.extend_from_slice(&size.to_le_bytes());
        assert_eq!(lone_record_len(&record), Some(record.len()));
        record
    }

    #[test]
    fn the_last_block_is_searched_only_as_far_as_it_was_read() {
        let record = crafted_lone_record();
        // The last block of the source is 1000 bytes. The buffer it was read into holds the
        // rest of a record that starts in it, from the block before.
        let block_len = 1000;
        let at = block_len - record.len() / 2;
        let mut block = vec![0u8; 4096];
        block[at..at + record.len()].copy_from_slice(&record);
        let search = |mut lone: LoneSearch<'_, '_>| {
            lone.hand_off(block.clone(), 0, block_len, true, block_len, 0);
            lone.finish().records.len()
        };
        assert_eq!(search(LoneSearch::new(None, true)), 0);
        std::thread::scope(|threads| assert_eq!(search(LoneSearch::new(Some(threads), true)), 0));
        // Read whole, it is found.
        let found = |mut lone: LoneSearch<'_, '_>| {
            lone.hand_off(block.clone(), 0, 4096, true, 4096, 0);
            lone.finish().records.len()
        };
        assert_eq!(found(LoneSearch::new(None, true)), 1);
    }

    #[test]
    fn a_search_with_threads_finds_the_manifests_that_one_without_finds() {
        use super::super::manifests::tests::{crafted_manifest, sample_template};
        // A lone record that the first block's search ends in, with a template manifest in a
        // binary value past where that search ends. The second block's search starts after
        // the record, with threads too.
        let manifest = crafted_manifest(&[sample_template()]);
        let record = lone_record_with(0x0e, &manifest);
        let len = 200_000;
        let searched_to = len - (EVTX_CHUNK_SIZE - 1);
        let mut source = vec![0u8; 300_000];
        // The value starts 46 bytes into the record.
        let at = searched_to - 40;
        source[at..at + record.len()].copy_from_slice(&record);
        let second = 100_000;
        let search = |source: &[u8], mut lone: LoneSearch<'_, '_>| {
            let block_len = len + 70_000;
            lone.hand_off(source[..block_len].to_vec(), 0, len, false, block_len, 0);
            let rest = source.len() - second;
            lone.hand_off(
                source[second..].to_vec(),
                second as u64,
                rest,
                true,
                rest,
                0,
            );
            let found = lone.finish();
            let mut reader = std::io::Cursor::new(source);
            let manifests = found.manifests.finish(&mut reader, source.len() as u64);
            (found.records.len(), manifests.manifests.len())
        };
        assert_eq!(search(&source, LoneSearch::new(None, true)), (1, 0));
        std::thread::scope(|threads| {
            assert_eq!(
                search(&source, LoneSearch::new(Some(threads), true)),
                (1, 0)
            )
        });
        // Without the record's magic, the manifest is found.
        source[at..at + 4].fill(0);
        assert_eq!(search(&source, LoneSearch::new(None, true)), (0, 1));
        std::thread::scope(|threads| {
            assert_eq!(
                search(&source, LoneSearch::new(Some(threads), true)),
                (0, 1)
            )
        });
    }

    #[test]
    fn each_sample_record_fits_its_own_template() {
        let mut checked = 0;
        let mut misfits = std::collections::BTreeMap::new();
        sample_instances(|chunk, layout| {
            let Ok(template) = read_chunk_template(chunk, layout.def_offset, &mut Names::checked())
            else {
                return;
            };
            assert_eq!(template.guid[..4], layout.template_id.to_le_bytes());
            let types: Vec<u8> = layout.descriptors.iter().map(|d| d.1).collect();
            checked += 1;
            if !template.fits(&types) {
                for tok in &template.body {
                    if let Tok::Substitution {
                        index, value_type, ..
                    } = *tok
                        && let Some(&found) = types.get(usize::from(index))
                        && found != value_type
                        && found != 0
                    {
                        *misfits.entry((value_type, found)).or_insert(0) += 1;
                    }
                }
            }
        });
        assert!(checked > 50_000, "{checked}");
        assert!(misfits.is_empty(), "{misfits:x?}");
    }
}
