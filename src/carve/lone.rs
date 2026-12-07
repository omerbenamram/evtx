//! Records found outside every carved chunk: lone records (see the [carve module
//! docs](super#lone-records)). This finds them while the source is scanned, finds their
//! templates, and writes them into chunks of their own with [`ChunkWriter`].

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::rc::Rc;

use super::portable::{
    ChunkWriter, Fail, RecordToWrite, Request, Space, Template, Templates, Tok, instance_layout,
    made_up_template, read_chunk_template, read_definition_body, read_stream,
};
use crate::Guid;
use crate::binxml::tokens::single_instance_offset;
use crate::evtx_chunk::{EVTX_CHUNK_HEADER_SIZE, EvtxChunkHeader};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC, Timestamp};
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

/// Where the template of a lone record (or of a template instance in one of its values) was
/// found. See the [module docs](super) for the order in which the sources are tried.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TemplateOrigin {
    /// The record defines it itself.
    Inline,
    /// Another record of the same lost chunk defines it: its definition is at this offset of
    /// the source.
    LostChunk {
        /// Where in the source the definition is.
        definition_offset: u64,
    },
    /// A carved chunk holds a template with the same GUID, or the same template ID and
    /// substitution types.
    CarvedChunk {
        /// Where in the source the chunk is.
        chunk_offset: u64,
    },
    /// Another lone record defines a template with the same GUID, or the same template ID and
    /// substitution types.
    LoneRecord {
        /// Where in the source the definition is.
        definition_offset: u64,
    },
    /// The WEVT cache holds a template with the same GUID, or the same template ID and
    /// substitution types.
    WevtCache {
        /// The template's GUID.
        guid: Guid,
    },
    /// Found nowhere. The record is rendered with a template that names nothing that was lost:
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
    /// One element `Value<n>` for each value of the template instance, in order, with its value
    /// type (as the manifest names it: `UnicodeString`, `UInt32`, `HexInt64`, `Sid`,
    /// `BinXml`, and `…Array` for arrays). An array's element repeats for each of its items, as
    /// any element whose value is an array does. `TemplateId` is the template ID that the
    /// instance names, the first 4 bytes of the lost template's GUID.
    MadeUp,
}

impl fmt::Display for TemplateOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TemplateOrigin::Inline => write!(f, "defined in the record"),
            TemplateOrigin::LostChunk { definition_offset } => {
                write!(f, "defined in its lost chunk at offset {definition_offset}")
            }
            TemplateOrigin::CarvedChunk { chunk_offset } => {
                write!(f, "from the chunk carved at offset {chunk_offset}")
            }
            TemplateOrigin::LoneRecord { definition_offset } => {
                write!(
                    f,
                    "from the lone record definition at offset {definition_offset}"
                )
            }
            TemplateOrigin::WevtCache { guid } => write!(f, "from the WEVT cache ({guid})"),
            TemplateOrigin::MadeUp => write!(f, "not found, values only"),
        }
    }
}

/// A record found outside every carved chunk, and how it was put into the virtual file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoneRecord {
    /// Where in the source the record starts.
    pub offset: u64,
    /// Its size, from its header.
    pub size: u32,
    /// Its event record ID, from its record header: the `event_record_id` that the parser
    /// gives it.
    pub event_record_id: u64,
    /// When it was written, from its record header: the `timestamp` that the parser gives it.
    pub timestamp: Timestamp,
    /// The virtual file's chunk that holds it. `None` for a record that, with its template
    /// and names written out, no longer fits in a chunk (it is logged, not rendered).
    pub chunk: Option<u64>,
    /// Where the template of its template instance was found.
    pub template: TemplateOrigin,
    /// Where the templates of the template instances in its BinXML values were found, in
    /// order. Most records have none.
    pub nested_templates: Vec<TemplateOrigin>,
}

/// The size of the record at the start of `bytes` (its magic), if it looks like a lone record:
/// its size is one a chunk can hold, the source holds it and its copy of its size, its
/// timestamp is from 1990 to 2100, and its BinXML is one template instance whose values end
/// where the record does.
pub(super) fn lone_record_len(bytes: &[u8]) -> Option<usize> {
    if !bytes.starts_with(EVTX_RECORD_MAGIC) {
        return None;
    }
    let size = bytes::read_u32_le(bytes, 4)? as usize;
    if !(EVTX_RECORD_HEADER_SIZE + 4 + 5..=MAX_RECORD_SIZE).contains(&size) {
        return None;
    }
    if bytes::read_u32_le(bytes, size - 4)? as usize != size {
        return None;
    }
    if !FILETIMES.contains(&bytes::read_u64_le(bytes, 16)?) {
        return None;
    }
    let body = &bytes[EVTX_RECORD_HEADER_SIZE..size - 4];
    let at = single_instance_offset(body)?;
    let layout = instance_layout(Space::Loose(body), at, body.len()).ok()?;
    matches!(&body[layout.end..], [] | [0, ..]).then_some(size)
}

/// Looks for lone records while the source is scanned for chunks.
#[derive(Default)]
struct LoneScan {
    /// Where each lone record found starts.
    found: Vec<u64>,
    /// The bytes of the source that carved chunks, copies included, hold: each chunk from its
    /// start to its end, merged where they overlap, in order.
    covered: Vec<Range<u64>>,
    /// Where the search goes on.
    from: u64,
}

impl LoneScan {
    /// A chunk holds the bytes of `range`.
    fn chunk_at(&mut self, range: Range<u64>) {
        match self.covered.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => self.covered.push(range),
        }
    }

    /// The bytes of a chunk that `offset` is in, if it is in one.
    fn chunk_holding(&self, offset: u64) -> Option<&Range<u64>> {
        let after = self.covered.partition_point(|range| range.end <= offset);
        self.covered
            .get(after)
            .filter(|range| range.start <= offset)
    }

    /// Where in `block`, the bytes of the source at `start`, to look for lone records: from
    /// where the last block's search ended, up to where each record found has 64 KiB after it
    /// in the block, or to its end (`at_end`).
    fn range(&self, start: u64, len: usize, at_end: bool) -> Range<u64> {
        let end = if at_end {
            start + len as u64
        } else {
            start + len.saturating_sub(EVTX_CHUNK_SIZE - 1) as u64
        };
        self.from.max(start).min(end)..end
    }

    /// Takes the lone records among the record magics `hits` of `block` (the bytes of the
    /// source at `start`), which are in `range`. The chunks that start there must have been
    /// seen.
    fn take(&mut self, block: &[u8], start: u64, range: Range<u64>, hits: &[u64]) {
        let mut at = range.start;
        for &offset in hits {
            if offset < at {
                continue;
            }
            // Records inside a chunk are its own, the stale ones in its slack too.
            if let Some(chunk) = self.chunk_holding(offset) {
                at = chunk.end;
                continue;
            }
            if let Some(len) = lone_record_len(&block[(offset - start) as usize..]) {
                self.found.push(offset);
                at = offset + len as u64;
            }
        }
        self.from = self.from.max(at).max(range.end);
    }
}

/// A block of the source to search for record magics.
struct Job {
    block: Vec<u8>,
    /// Where in the source it starts.
    start: u64,
    /// How much of it to search.
    len: usize,
    range: Range<u64>,
}

/// Searches each block of the source for lone records once the scan for chunks is done with it.
///
/// That search costs about as much as the search for chunks. With threads, it runs on a thread
/// of its own while the next block is read, which is most of what the scan costs, and so costs
/// little more time: the block it searches is handed over, and the scan goes on in another.
pub(super) struct LoneSearch {
    scan: LoneScan,
    /// The thread: where blocks go, and where they come back with the magics found in them.
    #[allow(clippy::type_complexity)]
    worker: Option<(
        std::sync::mpsc::SyncSender<Job>,
        std::sync::mpsc::Receiver<(Job, Option<Vec<u64>>)>,
    )>,
    /// Whether the thread has a block.
    pending: bool,
}

impl LoneSearch {
    /// A search on the calling thread.
    pub(super) fn here() -> Self {
        LoneSearch {
            scan: LoneScan::default(),
            worker: None,
            pending: false,
        }
    }

    /// A search on a thread of `scope`.
    pub(super) fn on_thread<'scope>(scope: &'scope std::thread::Scope<'scope, '_>) -> Self {
        let (jobs, inbox) = std::sync::mpsc::sync_channel::<Job>(1);
        let (outbox, done) = std::sync::mpsc::sync_channel(1);
        scope.spawn(move || {
            while let Ok(job) = inbox.recv() {
                // A panic gives the block back unsearched, rather than taking it with the
                // thread.
                let hits = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    find_magic(&job.block[..job.len], job.start, job.range.clone())
                }))
                .ok();
                if outbox.send((job, hits)).is_err() {
                    break;
                }
            }
        });
        LoneSearch {
            scan: LoneScan::default(),
            worker: Some((jobs, done)),
            pending: false,
        }
    }

    /// A chunk holds the bytes of the source in `range`: from its start to the end of its 64
    /// KiB, or to the first byte of them that can't be read, if that is before. The chunks
    /// must come in the order of their starts.
    pub(super) fn chunk_at(&mut self, range: Range<u64>) {
        self.scan.chunk_at(range);
    }

    /// Takes the block that the scan for chunks is done with: its first `len` bytes are the
    /// source at `start`, and its first `block_len` bytes are what was read. Gives the buffer
    /// to read the next block into, with the last `carried` bytes of this one at its start.
    pub(super) fn hand_off(
        &mut self,
        mut block: Vec<u8>,
        start: u64,
        len: usize,
        at_end: bool,
        block_len: usize,
        carried: usize,
    ) -> Vec<u8> {
        let Some((jobs, _)) = &self.worker else {
            let range = self.scan.range(start, len, at_end);
            let hits = find_magic(&block[..len], start, range.clone());
            self.scan.take(&block[..len], start, range, &hits);
            block.copy_within(block_len - carried..block_len, 0);
            return block;
        };
        let jobs = jobs.clone();
        let mut next = self.wait().unwrap_or_else(|| vec![0; block.len()]);
        next[..carried].copy_from_slice(&block[block_len - carried..block_len]);
        let range = self.scan.range(start, len, at_end);
        let job = Job {
            block,
            start,
            len,
            range,
        };
        match jobs.send(job) {
            Ok(()) => self.pending = true,
            // The thread is gone: the block is searched here.
            Err(std::sync::mpsc::SendError(job)) => {
                log::warn!("carving: the search for lone records goes on without its thread");
                self.worker = None;
                self.search_here(&job);
            }
        }
        next
    }

    /// Searches `job` on this thread.
    fn search_here(&mut self, job: &Job) {
        let hits = find_magic(&job.block[..job.len], job.start, job.range.clone());
        self.scan
            .take(&job.block[..job.len], job.start, job.range.clone(), &hits);
    }

    /// Takes the lone records of the block the thread has, if it has one, and gives its
    /// buffer back.
    fn wait(&mut self) -> Option<Vec<u8>> {
        if !std::mem::take(&mut self.pending) {
            return None;
        }
        let Ok((job, hits)) = self.worker.as_ref()?.1.recv() else {
            // The thread doesn't end while it has a block (a panic in the search is caught),
            // so this does not happen. Should it, the block is gone with it.
            log::warn!("carving: the search for lone records lost its thread and a block");
            self.worker = None;
            return None;
        };
        match hits {
            Some(hits) => {
                self.scan
                    .take(&job.block[..job.len], job.start, job.range, &hits);
            }
            None => {
                log::warn!(
                    "carving: the search for lone records failed on its thread at offset {}, \
                     and is done here",
                    job.start
                );
                self.search_here(&job);
            }
        }
        Some(job.block)
    }

    /// Where each lone record found starts, once the last block is searched.
    pub(super) fn finish(mut self) -> Vec<u64> {
        self.wait();
        self.scan.found
    }
}

/// Where the record magics in `range` of `block` (the bytes of the source at `start`) are,
/// in order.
fn find_magic(block: &[u8], start: u64, range: Range<u64>) -> Vec<u64> {
    let from = (range.start - start) as usize;
    let until = ((range.end - start) as usize + EVTX_RECORD_MAGIC.len() - 1).min(block.len());
    memchr::memmem::find_iter(&block[from..until], EVTX_RECORD_MAGIC)
        .map(|hit| range.start + hit as u64)
        .filter(|&offset| offset < range.end)
        .collect()
}

/// What lone records add to the virtual file: their chunks, and where each record came from.
#[derive(Default)]
pub(super) struct LoneChunks {
    pub(super) chunks: Vec<Vec<u8>>,
    pub(super) records: Vec<LoneRecord>,
}

/// A lone record found in the source. Its bytes are read again when it is written, so that
/// they are not all held at once.
struct Lone {
    offset: u64,
    size: u32,
    event_record_id: u64,
    filetime: u64,
    key: RecordKey,
}

/// Tells a record's bytes from another's without keeping them: their length, CRC32 and
/// SipHash. Two different records with the same key would need both hashes to collide at once.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RecordKey {
    len: usize,
    crc: u32,
    hash: u64,
}

impl RecordKey {
    fn of(bytes: &[u8]) -> Self {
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
    #[cfg_attr(not(feature = "wevt_templates"), allow(dead_code))]
    Wevt(String),
}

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

/// Options for finding lone records' templates.
pub(super) struct Sources<'o> {
    /// Each carved chunk, in the order of their starts: where it starts, and where the bytes
    /// read for it end.
    pub(super) carved: &'o [(u64, u64)],
    #[cfg(feature = "wevt_templates")]
    pub(super) wevt_cache: Option<&'o crate::wevt_templates::WevtCache>,
}

/// Reads the bytes of the source from `offset` up to `end` into a 64 KiB buffer, zeros after.
fn read_window<R: Read + Seek>(source: &mut R, offset: u64, end: u64) -> Vec<u8> {
    read_bytes(source, offset, EVTX_CHUNK_SIZE, end)
}

/// Reads `len` bytes of the source at `offset`, zeros from `end` on, and where the source
/// can't be read.
fn read_bytes<R: Read + Seek>(source: &mut R, offset: u64, len: usize, end: u64) -> Vec<u8> {
    let mut window = vec![0u8; len];
    let len = end.saturating_sub(offset).min(len as u64) as usize;
    if len > 0 {
        // What can't be read stays zeros.
        let _ = super::read_or_zero(source, offset, &mut window[..len]);
    }
    window
}

/// The bytes of the lone record at `offset`, if they can be read and still hold up.
fn read_lone<R: Read + Seek>(source: &mut R, source_len: u64, offset: u64) -> Option<Vec<u8>> {
    let mut head = [0u8; 8];
    source.seek(SeekFrom::Start(offset)).ok()?;
    source.read_exact(&mut head).ok()?;
    let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
    if size > MAX_RECORD_SIZE || offset.saturating_add(size as u64) > source_len {
        return None;
    }
    let mut bytes = vec![0u8; size.max(head.len())];
    source.seek(SeekFrom::Start(offset)).ok()?;
    source.read_exact(&mut bytes).ok()?;
    // The scan read it as it reads now, unless the source changed.
    (lone_record_len(&bytes) == Some(size)).then_some(bytes)
}

/// Reads the lone records found at `offsets`, finds their templates, and writes them into
/// chunks. `first_chunk` is the number in the virtual file of the first of those chunks.
pub(super) fn build<R: Read + Seek>(
    source: &mut R,
    source_len: u64,
    offsets: &[u64],
    sources: &Sources<'_>,
    first_chunk: u64,
) -> LoneChunks {
    if offsets.is_empty() {
        return LoneChunks::default();
    }
    let mut resolver = Resolver {
        source,
        source_len,
        templates: Vec::new(),
        known: HashMap::new(),
        carved: sources.carved,
        groups: Vec::new(),
        by_guid: HashMap::new(),
        by_id: HashMap::new(),
        windows: Vec::new(),
        lone_definitions: HashMap::new(),
        #[cfg(feature = "wevt_templates")]
        wevt_cache: sources.wevt_cache,
        origins: Vec::new(),
        base: None,
    };
    let records = resolver.read_records(offsets);
    let records = resolver.index_carved_chunks(records);
    #[cfg(feature = "wevt_templates")]
    resolver.index_wevt_cache();

    let mut out = LoneChunks::default();
    let mut writer = ChunkWriter::new();
    for record in &records {
        let Some(bytes) = read_lone(resolver.source, source_len, record.offset)
            .filter(|bytes| RecordKey::of(bytes) == record.key)
        else {
            log::warn!(
                "carving: the lone record at offset {} could not be read again",
                record.offset
            );
            continue;
        };
        let Some((body, mut origins)) = resolver.read_record(record, &bytes) else {
            log::warn!(
                "carving: the lone record at offset {} could not be read",
                record.offset
            );
            continue;
        };
        drop(bytes);
        let to_write = RecordToWrite {
            event_record_id: record.event_record_id,
            filetime: record.filetime,
            body: &body,
        };
        let mut added = writer.add(&to_write, &resolver.templates);
        if !added && !writer.is_empty() {
            out.chunks
                .push(std::mem::replace(&mut writer, ChunkWriter::new()).finish());
            added = writer.add(&to_write, &resolver.templates);
        }
        let chunk = added.then(|| first_chunk + out.chunks.len() as u64);
        if !added {
            log::warn!(
                "carving: the lone record at offset {} does not fit in a chunk with its template",
                record.offset
            );
        }
        let template = if origins.is_empty() {
            TemplateOrigin::MadeUp
        } else {
            origins.remove(0)
        };
        out.records.push(LoneRecord {
            offset: record.offset,
            size: record.size,
            event_record_id: record.event_record_id,
            timestamp: filetime_to_timestamp(record.filetime).unwrap_or_default(),
            chunk,
            template,
            nested_templates: origins,
        });
    }
    if !writer.is_empty() {
        out.chunks.push(writer.finish());
    }
    out
}

struct Resolver<'s, R> {
    source: &'s mut R,
    source_len: u64,
    /// The templates found, which instances name by index.
    templates: Vec<Template>,
    known: HashMap<Template, usize>,
    carved: &'s [(u64, u64)],
    /// The templates that may be used, one group for each GUID.
    groups: Vec<Group>,
    by_guid: HashMap<[u8; 16], usize>,
    /// The groups by template ID (the first 4 bytes of their GUID), in the order to try them.
    by_id: HashMap<u32, Vec<usize>>,
    /// 64 KiB buffers of the source, by where they start and end, the last used last.
    windows: Vec<((u64, u64), Rc<Vec<u8>>)>,
    /// Where the lost chunks started that lone records define templates in, by the template
    /// ID and definition offset, in order.
    lone_definitions: HashMap<(u32, u32), Vec<u64>>,
    #[cfg(feature = "wevt_templates")]
    wevt_cache: Option<&'s crate::wevt_templates::WevtCache>,
    /// Where the templates of the record being read came from, in order.
    origins: Vec<TemplateOrigin>,
    /// Where the lost chunk of the record being read started, when that is known.
    base: Option<u64>,
}

impl<R: Read + Seek> Resolver<'_, R> {
    /// The 64 KiB of the source at `offset`, up to `end`.
    fn window(&mut self, offset: u64, end: u64) -> Rc<Vec<u8>> {
        let key = (offset, end);
        if let Some(i) = self.windows.iter().position(|(at, _)| *at == key) {
            let entry = self.windows.remove(i);
            self.windows.push(entry);
        } else {
            if self.windows.len() == WINDOWS_KEPT {
                self.windows.remove(0);
            }
            let window = Rc::new(read_window(self.source, offset, end));
            self.windows.push((key, window));
        }
        Rc::clone(&self.windows.last().expect("just pushed").1)
    }

    fn lost_chunk(&mut self, base: u64) -> Rc<Vec<u8>> {
        let end = base
            .saturating_add(EVTX_CHUNK_SIZE as u64)
            .min(self.source_len);
        self.window(base, end)
    }

    fn add_template(&mut self, template: Template) -> usize {
        if let Some(&index) = self.known.get(&template) {
            return index;
        }
        self.templates.push(template.clone());
        self.known.insert(template, self.templates.len() - 1);
        self.templates.len() - 1
    }

    /// Reads the lone records at `offsets`, without exact copies, and lists the template
    /// definitions they hold.
    fn read_records(&mut self, offsets: &[u64]) -> Vec<Lone> {
        let mut seen = HashSet::new();
        let mut records = Vec::new();
        for &offset in offsets {
            let Some(bytes) = read_lone(self.source, self.source_len, offset) else {
                log::warn!("carving: the lone record at offset {offset} could not be read");
                continue;
            };
            let key = RecordKey::of(&bytes);
            if !seen.insert(key) {
                log::debug!("carving: the lone record at offset {offset} is a copy");
                continue;
            }
            self.index_lone_definitions(offset, &bytes);
            records.push(Lone {
                offset,
                size: bytes.len() as u32,
                event_record_id: bytes::read_u64_le(&bytes, 8).unwrap_or_default(),
                filetime: bytes::read_u64_le(&bytes, 16).unwrap_or_default(),
                key,
            });
        }
        for bases in self.lone_definitions.values_mut() {
            bases.sort_unstable();
            bases.dedup();
        }
        records
    }

    /// Lists the templates of each carved chunk, and leaves out the lone records that are a
    /// record of one of them.
    fn index_carved_chunks(&mut self, mut records: Vec<Lone>) -> Vec<Lone> {
        let mut by_key: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
        for (i, record) in records.iter().enumerate() {
            by_key
                .entry((record.event_record_id, record.filetime))
                .or_default()
                .push(i);
        }
        let mut ids: Vec<u64> = records
            .iter()
            .map(|record| record.event_record_id)
            .collect();
        ids.sort_unstable();
        let mut copies: HashSet<usize> = HashSet::new();
        for (chunk, &(offset, end)) in self.carved.iter().enumerate() {
            // Its header and template definition headers are all that is read of it, unless
            // the range of record IDs it names holds the ID of a lone record.
            let header = read_bytes(self.source, offset, EVTX_CHUNK_HEADER_SIZE, end);
            let Ok(parsed) = EvtxChunkHeader::from_bytes(&header) else {
                continue;
            };
            for (def_offset, guid) in template_table(&header, |at| {
                read_bytes(self.source, offset + u64::from(at), 20, end)
            }) {
                self.add_candidate(guid, Candidate::Carved { chunk, def_offset });
            }
            let first = ids.partition_point(|&id| id < parsed.first_event_record_id);
            if ids
                .get(first)
                .is_none_or(|&id| id > parsed.last_event_record_id)
            {
                continue;
            }
            let data = read_window(self.source, offset, end);
            // The chunk's records, live and stale.
            let mut at = EVTX_CHUNK_HEADER_SIZE;
            while let Some(hit) = memchr::memmem::find(&data[at..], EVTX_RECORD_MAGIC) {
                let start = at + hit;
                at = start + 1;
                let (Some(size), Some(id), Some(filetime)) = (
                    bytes::read_u32_le(&data, start + 4),
                    bytes::read_u64_le(&data, start + 8),
                    bytes::read_u64_le(&data, start + 16),
                ) else {
                    continue;
                };
                let Some(same) = by_key.get(&(id, filetime)) else {
                    continue;
                };
                let Some(record) = data.get(start..start.saturating_add(size as usize)) else {
                    continue;
                };
                let key = RecordKey::of(record);
                copies.extend(same.iter().copied().filter(|&i| records[i].key == key));
            }
        }
        let mut i = 0;
        records.retain(|record| {
            let keep = !copies.contains(&i);
            if !keep {
                log::debug!(
                    "carving: the lone record at offset {} is a record of a carved chunk",
                    record.offset
                );
            }
            i += 1;
            keep
        });
        records
    }

    /// Lists the template definitions that the lone record at `offset` holds, in its values
    /// too.
    fn index_lone_definitions(&mut self, offset: u64, bytes: &[u8]) {
        let mut at = EVTX_RECORD_HEADER_SIZE;
        while let Some(hit) = memchr::memchr(0x0c, &bytes[at..]) {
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
            let Some(base) = lost_chunk_base(position, def_offset) else {
                continue;
            };
            self.lone_definitions
                .entry((id, def_offset))
                .or_default()
                .push(base);
            self.add_candidate(guid, Candidate::Lost { base, def_offset });
        }
    }

    #[cfg(feature = "wevt_templates")]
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
            let guid = guid.to_bytes();
            let candidate = Candidate::Wevt(key.to_string());
            self.add_candidate(guid, candidate);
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
        self.groups[group].candidates.push(candidate);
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
                let (offset, end) = self.carved[chunk];
                let data = self.window(offset, end);
                read_chunk_template(&data, def_offset)
            }
            Candidate::Lost { base, def_offset } => {
                let data = self.lost_chunk(base);
                read_chunk_template(&data, def_offset)
            }
            Candidate::Wevt(ref key) => self.wevt_template(key),
        };
        match template {
            Ok(template) => Some(self.add_template(template)),
            Err(err) => {
                log::debug!("carving: a template could not be read: {err}");
                None
            }
        }
    }

    #[cfg(feature = "wevt_templates")]
    fn wevt_template(&mut self, key: &str) -> Result<Template, Fail> {
        let cache = self.wevt_cache.ok_or("no WEVT cache")?;
        let fragment = cache.binxml_fragment(key).ok_or("not in the WEVT cache")?;
        let guid = Guid::parse(key).ok_or("not a GUID")?.to_bytes();
        let body = read_definition_body(Space::Wevt(fragment), 0, fragment.len())?;
        Ok(Template { guid, body })
    }

    #[cfg(not(feature = "wevt_templates"))]
    fn wevt_template(&mut self, _key: &str) -> Result<Template, Fail> {
        Err("no WEVT cache")
    }

    /// Where `candidate` comes from.
    fn origin(&self, candidate: &Candidate) -> TemplateOrigin {
        match *candidate {
            Candidate::Carved { chunk, .. } => TemplateOrigin::CarvedChunk {
                chunk_offset: self.carved[chunk].0,
            },
            Candidate::Lost { base, def_offset } => TemplateOrigin::LoneRecord {
                definition_offset: base + u64::from(def_offset),
            },
            Candidate::Wevt(ref key) => TemplateOrigin::WevtCache {
                guid: Guid::parse(key).unwrap_or_else(|| Guid::from_bytes([0; 16])),
            },
        }
    }

    /// The BinXML of a lone record, whose bytes are `bytes`, with its templates found, and
    /// where they came from.
    fn read_record(
        &mut self,
        record: &Lone,
        bytes: &[u8],
    ) -> Option<(Vec<Tok>, Vec<TemplateOrigin>)> {
        let body = &bytes[EVTX_RECORD_HEADER_SIZE..bytes.len() - 4];
        let start = record.offset + EVTX_RECORD_HEADER_SIZE as u64;
        let base = self.record_base(record, body);
        let mut tokens = None;
        if let Some(base) = base {
            // Read in its chunk, where offsets say where things are.
            let chunk = self.lost_chunk(base);
            let from = (start - base) as usize;
            self.origins.clear();
            self.base = Some(base);
            tokens = read_stream(
                Space::Chunk(&chunk),
                from,
                from + body.len(),
                false,
                self,
                0,
            )
            .inspect_err(|err| log::debug!("carving: lone record in its chunk: {err}"))
            .ok();
        }
        if tokens.is_none() {
            self.origins.clear();
            self.base = None;
            tokens = read_stream(Space::Loose(body), 0, body.len(), false, self, 0)
                .inspect_err(|err| log::debug!("carving: lone record: {err}"))
                .ok();
        }
        let mut tokens = tokens?;
        // A record ends at the end of its stream, which some records leave out.
        if !matches!(tokens.last(), Some(Tok::Raw(raw)) if raw == &[0]) {
            tokens.push(Tok::Raw(vec![0]));
        }
        Some((tokens, std::mem::take(&mut self.origins)))
    }

    /// Where the lost chunk of `record` started: as its own template definition says; or the
    /// carved chunk that it lies in, past where that chunk's bytes end (a hole that can't be
    /// read cut the chunk short); or as the definition of another lone record says, one whose
    /// chunk this record lies in and that defines the template this record uses where this
    /// record says it is.
    fn record_base(&self, record: &Lone, body: &[u8]) -> Option<u64> {
        let at = single_instance_offset(body)?;
        let layout = instance_layout(Space::Loose(body), at, body.len()).ok()?;
        let end = record.offset + u64::from(record.size);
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
            .partition_point(|&(start, _)| start <= record.offset);
        if let Some(&(start, _)) = after.checked_sub(1).map(|i| &self.carved[i])
            && fits(start)
        {
            return Some(start);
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

    /// The template for `request`, and where it came from.
    fn find_template(&mut self, request: &Request<'_>) -> (usize, TemplateOrigin) {
        let id = request.template_id;
        let starts_with_id = |guid: &[u8; 16]| guid[..4] == id.to_le_bytes();
        let mut guid = None;
        // The instance's own definition.
        if let Some((own_guid, ref body)) = request.inline
            && starts_with_id(&own_guid)
        {
            guid = Some(own_guid);
            match read_definition_body(request.space, body.start, body.end) {
                Ok(body) => {
                    let index = self.add_template(Template {
                        guid: own_guid,
                        body,
                    });
                    return (index, TemplateOrigin::Inline);
                }
                Err(err) => log::debug!("carving: a record's own template: {err}"),
            }
        }
        // Elsewhere in its lost chunk.
        if request.inline.is_none()
            && let Space::Chunk(chunk) = request.space
            && let Some(base) = self.base
            && let Some(found) = bytes::read_array::<16>(chunk, request.def_offset as usize + 4)
            && starts_with_id(&found)
        {
            guid = Some(found);
            match read_chunk_template(chunk, request.def_offset) {
                Ok(template) => {
                    let index = self.add_template(template);
                    // The chunk can be a carved one, cut short before this record.
                    if self
                        .carved
                        .binary_search_by_key(&base, |&(start, _)| start)
                        .is_ok()
                    {
                        let chunk_offset = base;
                        return (index, TemplateOrigin::CarvedChunk { chunk_offset });
                    }
                    let definition_offset = base + u64::from(request.def_offset);
                    return (index, TemplateOrigin::LostChunk { definition_offset });
                }
                Err(err) => log::debug!("carving: a template in a lost chunk: {err}"),
            }
        }
        // The same GUID, or else the same ID, with substitutions that take the values.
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
                return (index, origin);
            }
        }
        let template = made_up_template(id, request.value_types);
        (self.add_template(template), TemplateOrigin::MadeUp)
    }
}

impl<R: Read + Seek> Templates for Resolver<'_, R> {
    fn find(&mut self, request: &Request<'_>) -> usize {
        let (index, origin) = self.find_template(request);
        self.origins.push(origin);
        index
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

/// The offsets and GUIDs of the template definitions in the template table of the chunk with
/// this `header`, whose bytes at an offset `read` gives.
fn template_table(header: &[u8], mut read: impl FnMut(u32) -> Vec<u8>) -> Vec<(u32, [u8; 16])> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    for bucket in 0..32 {
        let mut offset = bytes::read_u32_le(header, 384 + bucket * 4).unwrap_or(0);
        while offset as usize >= EVTX_CHUNK_HEADER_SIZE
            && (offset as usize) + 24 <= EVTX_CHUNK_SIZE
            && seen.insert(offset)
        {
            // Its link to the next definition, and its GUID.
            let definition = read(offset);
            found.push((offset, bytes::le(&definition[4..20])));
            offset = bytes::read_u32_le(&definition, 0).unwrap_or(0);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evtx_parser::EVTX_FILE_HEADER_SIZE;

    /// Each template instance at the top of a record of the sample logs, with its chunk.
    fn sample_instances(mut f: impl FnMut(&[u8], &super::super::portable::InstanceLayout)) {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/samples");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "evtx") {
                continue;
            }
            let log = std::fs::read(&path).unwrap();
            for chunk in log
                .get(EVTX_FILE_HEADER_SIZE..)
                .unwrap_or_default()
                .chunks_exact(EVTX_CHUNK_SIZE)
            {
                let Ok(header) = EvtxChunkHeader::from_bytes(chunk) else {
                    continue;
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
            }
        }
    }

    #[test]
    fn each_sample_record_fits_its_own_template() {
        let mut checked = 0;
        let mut misfits = std::collections::BTreeMap::new();
        sample_instances(|chunk, layout| {
            let Ok(template) = read_chunk_template(chunk, layout.def_offset) else {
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
