use std::sync::{Arc, LazyLock};

use bumpalo::Bump;
use log::{debug, info, trace};
use memchr::memmem;

use crate::binxml::ir::{IrTemplateCache, build_record_content};
use crate::err::{
    ChunkError, DeserializationError, DeserializationResult, EvtxChunkResult, EvtxError,
};
use crate::evtx_record::{
    EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC, EvtxRecord, RecordHeader, whole_record_end,
};
use crate::string_cache::LazyStringCache;
use crate::utils::bytes;
use crate::utils::windows::FileTime;
use crate::{ParserSettings, checksum_ieee};

/// Size in bytes of an EVTX chunk header.
pub const EVTX_CHUNK_HEADER_SIZE: usize = 512;
pub(crate) const CHUNK_MAGIC: &[u8; 8] = b"ElfChnk\0";

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ChunkFlags: u32 {
        const EMPTY = 0x0;
        const DIRTY = 0x1;
        const NO_CRC32 = 0x4;
    }
}

#[derive(Debug, Clone)]
pub struct EvtxChunkHeader {
    pub first_event_record_number: u64,
    pub last_event_record_number: u64,
    pub first_event_record_id: u64,
    pub last_event_record_id: u64,
    pub header_size: u32,
    pub last_event_record_data_offset: u32,
    pub free_space_offset: u32,
    pub events_checksum: u32,
    pub header_chunk_checksum: u32,
    pub flags: ChunkFlags,
    // A list of buckets containing the offsets of all strings in the chunk.
    // Each bucket contains an initial offset for a `BinXmlNameLink`, which in turn contains
    // the offset for the next strings.
    // Empty buckets are given the value 0.
    //  ----------       ------------------
    // |          |     |                  |
    // |  offset  | --> |  BinXmlNameLink  | ---> 0
    // |          |     |                  |
    //  ----------       ------------------
    strings_offsets: [u32; 64],
    template_offsets: [u32; 32],
    /// Keep the original signature so the record iterator can report a damaged header.
    magic: [u8; 8],
}

/// How to read the chunk header. A request to validate checksums takes precedence
/// over recovering records without a header, since there are no checksums to verify.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkMode {
    Read,
    Validate,
    Recover,
}

impl ChunkMode {
    pub(crate) fn new(validate: bool, recover: bool) -> Self {
        if validate {
            Self::Validate
        } else if recover {
            Self::Recover
        } else {
            Self::Read
        }
    }
}

/// A struct which owns all the data associated with a chunk.
/// See EvtxChunk for more.
pub struct EvtxChunkData {
    pub header: EvtxChunkHeader,
    pub data: Vec<u8>,
    /// The chunk's number in the file, which errors about its records name. The chunks that
    /// [`EvtxParser`](crate::EvtxParser) reads have it; [`EvtxChunkData::new`] leaves it `None`.
    pub number: Option<u64>,
}

impl EvtxChunkData {
    /// Construct a new chunk from the given data.
    /// Note that even when validate_checksum is set to false, the header magic is still checked.
    pub fn new(data: Vec<u8>, validate_checksum: bool) -> EvtxChunkResult<Self> {
        Self::read(data, ChunkMode::new(validate_checksum, false))
    }

    /// Only a full chunk at a known offset can be recovered without its header.
    /// Its records iterator reports the header error before carving the data.
    pub(crate) fn read(data: Vec<u8>, mode: ChunkMode) -> EvtxChunkResult<Self> {
        let header = match EvtxChunkHeader::from_bytes(&data) {
            Err(DeserializationError::InvalidEvtxChunkMagic { magic })
                if mode == ChunkMode::Recover && data.len() == crate::EVTX_CHUNK_SIZE =>
            {
                EvtxChunkHeader::lost(magic)
            }
            header => header?,
        };
        let chunk = EvtxChunkData {
            header,
            data,
            number: None,
        };
        if mode == ChunkMode::Validate
            && let Some(err) = chunk.checksum_error()
        {
            return Err(err);
        }

        Ok(chunk)
    }

    /// Require that the settings live at least as long as &self.
    pub fn parse(&mut self, settings: Arc<ParserSettings>) -> EvtxChunkResult<EvtxChunk<'_>> {
        Ok(EvtxChunk::new_with_arena(
            &self.data,
            &self.header,
            settings,
            Bump::new(),
            Default::default(),
            self.number,
        ))
    }

    /// Computed CRC32 of the header (bytes 0..120 and 128..512).
    fn header_crc(&self) -> u32 {
        chunk_header_crc(&self.data)
    }

    pub fn validate_data_checksum(&self) -> bool {
        if self.header.is_lost() {
            return false;
        }
        self.header.flags.contains(ChunkFlags::NO_CRC32)
            || events_crc_matches(&self.data, &self.header)
    }

    pub fn validate_header_checksum(&self) -> bool {
        if self.header.is_lost() {
            return false;
        }
        self.header.flags.contains(ChunkFlags::NO_CRC32)
            || self.header.header_chunk_checksum == self.header_crc()
    }

    pub fn validate_checksum(&self) -> bool {
        !self.header.is_lost() && self.checksum_error().is_none()
    }

    /// The first check `validate_checksum` fails: the header's CRC32, then the records'.
    fn checksum_error(&self) -> Option<ChunkError> {
        if self.header.flags.contains(ChunkFlags::NO_CRC32) {
            return None;
        }
        let (expected, found) = (self.header.header_chunk_checksum, self.header_crc());
        if expected != found {
            return Some(ChunkError::InvalidChunkHeaderChecksum { expected, found });
        }
        let offset = self.header.free_space_offset;
        let Some(records) = self.data.get(EVTX_CHUNK_HEADER_SIZE..offset as usize) else {
            return Some(ChunkError::InvalidFreeSpaceOffset { offset });
        };
        let (expected, found) = (self.header.events_checksum, checksum_ieee(records));
        (expected != found).then_some(ChunkError::InvalidChunkChecksum { expected, found })
    }
}

/// A struct which can hold references to chunk data (`EvtxChunkData`).
/// All references are created together,
/// and can be assume to live for the entire duration of the parsing phase.
/// See more info about lifetimes in `IterChunkRecords`.
#[derive(Debug)]
pub struct EvtxChunk<'chunk> {
    pub data: &'chunk [u8],
    pub header: &'chunk EvtxChunkHeader,
    pub(crate) string_cache: LazyStringCache<'chunk>,
    #[doc(hidden)]
    pub arena: Bump,

    pub(crate) settings: Arc<ParserSettings>,
    /// Lazily-populated per-chunk program caches for `EvtxRecord::into_*`.
    pub(crate) render_caches: std::cell::RefCell<crate::binxml::compiled::RenderCaches>,
    /// What `EvtxRecord::into_*` may still spend on this pass over the chunk's records.
    pub(crate) render_budget: crate::binxml::compiled::ChunkBudget,
    /// Cross-chunk compiled-program store (per parser run; fresh per chunk
    /// when constructed through the public standalone-chunk API).
    pub(crate) program_store: std::sync::Arc<crate::binxml::compiled::ProgramStore>,
    /// The chunk's number in the file, when the parser read it, for where errors are.
    pub(crate) number: Option<u64>,
}

impl<'chunk> EvtxChunk<'chunk> {
    /// A chunk over `data` and its already parsed `header`. It always succeeds, and returns a
    /// `Result` only because it used to fail on a damaged string table. That now costs only
    /// the cache of the table's names, which records then read where they are.
    pub fn new(
        data: &'chunk [u8],
        header: &'chunk EvtxChunkHeader,
        settings: Arc<ParserSettings>,
    ) -> EvtxChunkResult<EvtxChunk<'chunk>> {
        Ok(EvtxChunk::new_with_arena(
            data,
            header,
            settings,
            Bump::new(),
            Default::default(),
            None,
        ))
    }

    /// See [`EvtxChunk::new`].
    ///
    /// The provided arena is reset before use, so any previously allocated chunk-scoped
    /// data is cleared while retaining the bump capacity.
    pub(crate) fn new_with_arena(
        data: &'chunk [u8],
        header: &'chunk EvtxChunkHeader,
        settings: Arc<ParserSettings>,
        mut arena: Bump,
        program_store: Arc<crate::binxml::compiled::ProgramStore>,
        number: Option<u64>,
    ) -> EvtxChunk<'chunk> {
        arena.reset();

        info!("Initializing string cache");
        let string_cache = LazyStringCache::new(data, &header.strings_offsets);

        EvtxChunk {
            header,
            data,
            string_cache,
            arena,
            settings,
            render_caches: Default::default(),
            render_budget: Default::default(),
            program_store,
            number,
        }
    }

    /// Iterate raw record windows (header walk only, no content build).
    /// Used by the compiled-template render path.
    pub(crate) fn iter_raw(&self) -> IterRawRecords<'_> {
        IterRawRecords {
            chunk: self,
            walk: Some(EVTX_CHUNK_HEADER_SIZE as u64),
            carve: 0..0,
            overwritten: None,
            stop_id: self.header.record_id_range().map(|ids| *ids.end()),
        }
    }

    /// Number of non-empty template-table buckets (cache size hint).
    pub(crate) fn estimated_template_buckets(&self) -> usize {
        self.header
            .template_offsets
            .iter()
            .filter(|&&offset| offset > 0)
            .count()
    }

    /// Return an iterator of records from the chunk.
    /// See `IterChunkRecords` for a more detailed explanation regarding the lifetime scopes of the
    /// resulting records.
    pub fn iter(&mut self) -> IterChunkRecords<'_> {
        // Each pass renders its records within a budget of its own.
        self.render_budget = Default::default();
        let estimated_template_buckets = self.estimated_template_buckets();
        IterChunkRecords {
            raw: self.iter_raw(),
            ir_template_cache: IrTemplateCache::with_capacity(
                estimated_template_buckets,
                &self.arena,
            ),
        }
    }
}

/// An iterator over a chunk, yielding records.
/// This iterator can be created using the `iter` function on `EvtxChunk`.
///
/// The 'a lifetime is (as can be seen in `iter`), smaller than the `chunk lifetime.
/// This is because we can only guarantee that the `EvtxRecord`s we are creating are valid for
/// the duration of the `EvtxChunk` borrow (records reference chunk-scoped data and allocations).
///
/// In practice we have
///
/// | EvtxChunkData ---------------------------------------| Must live the longest, contain the actual data we refer to.
///
/// | EvtxChunk<'chunk>: ---------------------------- | Borrows `EvtxChunkData`.
///     &'chunk EvtxChunkData, StringCache, Bump
///
/// | IterChunkRecords<'a: 'chunk>:  ----- | Borrows `EvtxChunk` for 'a, but will only yield `EvtxRecord<'a>`.
///     &'a EvtxChunkData<'chunk>
///
/// The reason we only keep a single 'a lifetime (and not 'chunk as well) is because we don't
/// care about the larger lifetime, and so it allows us to simplify the definition of the struct.
pub struct IterChunkRecords<'a> {
    raw: IterRawRecords<'a>,
    /// Per-iterator template cache used during streaming tree construction.
    ir_template_cache: IrTemplateCache<'a>,
}

impl IterChunkRecords<'_> {
    /// Takes `record`, carved from the chunk's slack, for noise: one that its caller could
    /// not render, as the chunk renderer takes one. Carving goes on just after its magic, as
    /// real records may sit inside the span it claimed.
    pub(crate) fn skip_noise(&mut self, record: &EvtxRecord<'_>) {
        debug_assert!(record.recovered);
        self.raw.rescan_after_binxml_at(record.binxml_offset);
    }
}

impl<'a> Iterator for IterChunkRecords<'a> {
    type Item = std::result::Result<EvtxRecord<'a>, EvtxError>;

    fn next(&mut self) -> Option<<Self as Iterator>::Item> {
        self.next_with(|_, _| None, std::convert::identity)
    }
}

impl<'a> IterChunkRecords<'a> {
    /// The next result of `Iterator::next`, passed through `finish`, unless
    /// `direct` renders the record first. It sees every raw hit, including
    /// those that will fail to decode. Return `None` for recovered records
    /// so the decoder can rescan past false hits.
    ///
    /// The built-in iterators use `direct` to render a live record straight
    /// from its bytes when they already know its template. When `direct`
    /// returns `None`, the record goes through the same decoder, error
    /// wrapping and recovery rules as `Iterator::next`. When it returns an
    /// error, that error is the record's result: the decoder does not try the
    /// record again. Recovered records always go through the decoder.
    ///
    /// `finish` gets every result that `Iterator::next` would yield, including
    /// errors. When a recovered record fails to parse or `finish` rejects it,
    /// scanning resumes one byte after its start. The callback can therefore
    /// see records that overlap a rejected one.
    pub(crate) fn next_with<T>(
        &mut self,
        mut direct: impl FnMut(&'a EvtxChunk<'a>, &RawRecord<'a>) -> Option<crate::err::Result<T>>,
        mut finish: impl FnMut(crate::err::Result<EvtxRecord<'a>>) -> crate::err::Result<T>,
    ) -> Option<crate::err::Result<T>> {
        let chunk = self.raw.chunk;
        loop {
            let raw = match self.raw.next()? {
                Ok(raw) => raw,
                Err(err) => return Some(finish(Err(err))),
            };

            if let Some(result) = direct(chunk, &raw) {
                return Some(result);
            }

            let cache = &mut self.ir_template_cache;
            let built = chunk
                .render_budget
                .build(|budget| build_record_content(raw.bytes, chunk, cache, budget));
            let result = match built {
                Ok((content, nodes)) => finish(Ok(EvtxRecord {
                    chunk,
                    event_record_id: raw.event_record_id,
                    timestamp: raw.filetime.saturating_timestamp(),
                    filetime: raw.filetime,
                    content,
                    nodes,
                    binxml_offset: raw.binxml_offset,
                    binxml_size: raw.bytes.len() as u32,
                    recovered: raw.recovered,
                })),
                // A hit that failed to parse never reaches the callback.
                Err(err) if raw.recovered => Err(err),
                Err(err) => return Some(finish(Err(EvtxError::record(raw.event_record_id, err)))),
            };
            if raw.recovered
                && let Err(err) = &result
            {
                debug!("Skipping carved record {}: {err:?}", raw.event_record_id);
                // The rejected hit may claim the bytes of another record.
                self.raw.rescan_after(&raw);
                continue;
            }
            return Some(result);
        }
    }
}

/// One raw record: identifying header fields plus its BinXML byte window.
pub(crate) struct RawRecord<'a> {
    pub(crate) event_record_id: u64,
    /// The time in the record's header, as it is stored.
    pub(crate) filetime: FileTime,
    pub(crate) binxml_offset: u64,
    pub(crate) bytes: &'a [u8],
    /// Carved from unallocated chunk space (see `ParserSettings::recover_records`).
    pub(crate) recovered: bool,
}

/// Iterator over raw record windows. Created by [`EvtxChunk::iter_raw`].
///
/// It walks the chunk's live records one after another, from the chunk header to the free
/// space (`free_space_offset`) or the last record (`last_event_record_id`). Past a record it
/// can't read, it reports the error and resyncs on the next live record (see
/// [`IterRawRecords::find_live_record`]). A record that does not end with the copy of its size
/// ends at the next one inside it. With `recover_records`, it also carves the stale
/// records between and after them.
pub(crate) struct IterRawRecords<'a> {
    chunk: &'a EvtxChunk<'a>,
    /// Where the next live record starts, or `None` past the live area.
    walk: Option<u64>,
    /// The span left to carve for stale records before walking on (`recover_records`).
    carve: std::ops::Range<u64>,
    /// Where a stale record lies over the end of the last live one. The walk breaks after them,
    /// and carving starts there (see [`IterRawRecords::cut_at_next_record`]).
    overwritten: Option<u64>,
    /// The ID of the chunk's last record, after which the walk ends: the header's last ID,
    /// unless its range says nothing ([`EvtxChunkHeader::record_id_range`]). An earlier record
    /// can have it too (see [`EvtxChunkHeader::has_no_record_after`]).
    stop_id: Option<u64>,
}

impl<'a> Iterator for IterRawRecords<'a> {
    type Item = std::result::Result<RawRecord<'a>, EvtxError>;

    fn next(&mut self) -> Option<<Self as Iterator>::Item> {
        loop {
            if !self.carve.is_empty()
                && let Some(raw) = self.carve_record()
            {
                return Some(Ok(raw));
            }
            let offset = self.walk?;
            if offset >= self.live_end() {
                self.skip_to(offset, None);
                if self.chunk.header.is_lost() {
                    let err = DeserializationError::InvalidEvtxChunkMagic {
                        magic: self.chunk.header.magic,
                    };
                    return Some(Err(EvtxError::chunk(
                        self.chunk.number.unwrap_or_default(),
                        err.into(),
                    )));
                }
                // The chunk's data ends where its header says more records are: the end of
                // the file cut the chunk off between two records.
                if self.cut_off()
                    && offset < u64::from(self.chunk.header.free_space_offset)
                    && let Err(err) = RecordHeader::checked_at(self.chunk.data, offset as usize)
                {
                    return Some(Err(self.unreadable_record(offset, err.into())));
                }
                continue;
            }
            match self.record_at(offset, false) {
                Ok((mut raw, mut end)) => {
                    if !self.ends_with_its_size(offset, end)
                        && let Some(cut) = self.cut_at_next_record(offset, end)
                    {
                        (raw.bytes, end) = cut;
                    }
                    if self.stop_id == Some(raw.event_record_id)
                        && self
                            .chunk
                            .header
                            .has_no_record_after(offset, self.live_end())
                    {
                        self.skip_to(end, None);
                    } else {
                        self.walk = Some(end);
                    }
                    return Some(Ok(raw));
                }
                Err(err) => {
                    let next = self.find_live_record(offset + 1, self.live_end());
                    self.skip_to(offset, next);
                    // Zeroes where a record should start are where the free space really
                    // starts when the header's `free_space_offset` is too large (issue
                    // #197), unless live records follow them.
                    if next.is_some() || !self.is_blank(&err, offset) {
                        return Some(Err(self.unreadable_record(offset, err)));
                    }
                }
            }
        }
    }
}

impl<'a> IterRawRecords<'a> {
    /// The error for a record at `offset` that can't be read.
    #[cold]
    fn unreadable_record(&self, offset: u64, source: EvtxError) -> EvtxError {
        EvtxError::FailedToReadRecordAt {
            chunk: self.chunk.number,
            offset,
            source: Box::new(source),
        }
    }

    /// Whether the chunk's data is shorter than a chunk: the end of its file cut it off.
    fn cut_off(&self) -> bool {
        self.chunk.data.len() < crate::evtx_parser::EVTX_CHUNK_SIZE
    }

    /// A zeroed record header, or one that the end of the chunk leaves no room for. In a chunk
    /// that the end of its file cut off, a header without room is a record lost, unless what
    /// is left of it is zeroes.
    fn is_blank(&self, err: &EvtxError, offset: u64) -> bool {
        match err {
            EvtxError::DeserializationError(
                DeserializationError::InvalidEvtxRecordHeaderMagic {
                    magic: [0, 0, 0, 0],
                },
            ) => true,
            EvtxError::DeserializationError(DeserializationError::Truncated { .. }) => {
                let rest = self.chunk.data.get(offset as usize..).unwrap_or_default();
                !self.cut_off() || rest.iter().all(|&byte| byte == 0)
            }
            _ => false,
        }
    }

    /// End of the live area: the free space, or the chunk's end when it says more.
    fn live_end(&self) -> u64 {
        u64::from(self.chunk.header.free_space_offset).min(self.chunk.data.len() as u64)
    }

    /// Walk on from `next` (`None`: no more live records). With `recover_records`, carve
    /// the stale records from `from` up to it, or to the chunk's end, first.
    fn skip_to(&mut self, from: u64, next: Option<u64>) {
        self.walk = next;
        let from = self.overwritten.take().unwrap_or(from);
        if self.chunk.settings.should_recover_records() {
            self.carve = from..next.unwrap_or(self.chunk.data.len() as u64);
        }
    }

    /// Whether the record from `start` to `end` ends with the copy of its size, after bytes that
    /// are not a record magic. After a magic, the copy can be the size of a record that starts
    /// 8 bytes before `end`: [`IterRawRecords::cut_at_next_record`] settles that.
    fn ends_with_its_size(&self, start: u64, end: u64) -> bool {
        bytes::read_u64_le(self.chunk.data, end as usize - 8).is_some_and(|tail| {
            tail >> 32 == end - start && tail as u32 != u32::from_le_bytes(*EVTX_RECORD_MAGIC)
        })
    }

    /// For the live record that runs from `start` to `end` by its size, and that a whole record
    /// starts inside: its BinXML up to that record, and where to walk on. Either its size is
    /// damaged and takes in the records after it, or a write to the chunk that was cut short
    /// left another record over its end. `None` when the record is its own to its end.
    ///
    /// A size that leads to the next record, or to the free space, is right unless live records
    /// fill the rest of its span: then a whole record inside it is its own data, and only the
    /// copy of its size is damaged.
    #[cold]
    fn cut_at_next_record(&mut self, start: u64, end: u64) -> Option<(&'a [u8], u64)> {
        debug_assert!(self.overwritten.is_none());
        let data = self.chunk.data;
        let any_id = 0..=u64::MAX;
        let (tail, live_end) = (end as usize - 8, self.live_end() as usize);
        // The copy of the size is there, after a record magic that starts no record: the
        // padding before the copy holds whatever the chunk held there before.
        if bytes::read_u32_le(data, tail + 4) == Some((end - start) as u32)
            && whole_record_end(data, tail, live_end, &any_id).is_none()
        {
            return None;
        }
        let leads_on = end as usize == live_end
            || bytes::read_u32_le(data, end as usize)
                == Some(u32::from_le_bytes(*EVTX_RECORD_MAGIC));
        let (cut, next) = if let Some(live) = self.find_live_record(start + 1, end)
            && (!leads_on || self.live_records_fill(live, end))
        {
            (live, live)
        } else if !leads_on && let Some(stale) = self.find_whole_record(start + 1, end, &any_id) {
            // A record of another pass of the log over the chunk: the walk breaks at `end`.
            self.overwritten = Some(stale);
            (stale, end)
        } else {
            return None;
        };
        let binxml = start as usize + EVTX_RECORD_HEADER_SIZE;
        Some((&data[binxml..binxml.max(cut as usize)], next))
    }

    /// Whether live records (see [`IterRawRecords::find_live_record`]) follow each other from
    /// `from` to `end`, with nothing between them or after the last.
    fn live_records_fill(&self, mut from: u64, end: u64) -> bool {
        let ids = self.live_ids();
        while from < end {
            match whole_record_end(self.chunk.data, from as usize, end as usize, &ids) {
                Some(next) => from = next as u64,
                None => return false,
            }
        }
        true
    }

    /// The record IDs of the chunk's live records: the chunk header's range, or any ID when
    /// the range says nothing ([`EvtxChunkHeader::record_id_range`]).
    fn live_ids(&self) -> std::ops::RangeInclusive<u64> {
        self.chunk.header.record_id_range().unwrap_or(0..=u64::MAX)
    }

    /// The offset of the next live record that starts in `[from, until)`: a record magic whose
    /// header and trailing size copy check out, whose record starts by the chunk's last record and
    /// ends in the live area, and whose ID is in the chunk header's range. A chunk caught
    /// while it was being reused (a volume shadow copy's, say) also holds records of the
    /// log's other pass over it, whose IDs are outside that range (see
    /// [`IterRawRecords::live_ids`]).
    fn find_live_record(&self, from: u64, until: u64) -> Option<u64> {
        let last = u64::from(self.chunk.header.last_event_record_data_offset);
        self.find_whole_record(from, until.min(last + 1), &self.live_ids())
    }

    /// The offset of the next record that starts in `[from, until)` and ends in the live area
    /// (see [`whole_record_end`]), with an ID in `ids`.
    fn find_whole_record(
        &self,
        mut from: u64,
        until: u64,
        ids: &std::ops::RangeInclusive<u64>,
    ) -> Option<u64> {
        let live_end = self.live_end() as usize;
        // Search up to the magic of a record that starts just before `until`.
        while let Some(pos) = self.find_magic(from, until + 3) {
            if whole_record_end(self.chunk.data, pos as usize, live_end, ids).is_some() {
                return Some(pos);
            }
            from = pos + 1;
        }
        None
    }

    /// The next record magic in `[from, until)`.
    fn find_magic(&self, from: u64, until: u64) -> Option<u64> {
        let data = self.chunk.data;
        let until = (until as usize).min(data.len());
        let from = (from as usize).min(until);
        // Made once: the search for whole records calls this for each magic that starts none.
        static MAGIC: LazyLock<memmem::Finder<'static>> =
            LazyLock::new(|| memmem::Finder::new(EVTX_RECORD_MAGIC));
        MAGIC
            .find(&data[from..until])
            .map(|hit| (from + hit) as u64)
    }

    /// Carve the next stale record that ends in the carve span, and move past it.
    // Not part of the walk over live records, which its search would slow down.
    #[inline(never)]
    fn carve_record(&mut self) -> Option<RawRecord<'a>> {
        while let Some(pos) = self.find_magic(self.carve.start, self.carve.end) {
            match self.record_at(pos, true) {
                Ok((raw, end)) if end <= self.carve.end => {
                    self.carve.start = end;
                    return Some(raw);
                }
                _ => self.carve.start = pos + 1,
            }
        }
        self.carve.start = self.carve.end;
        None
    }

    /// Resume carving just after `raw`'s magic, for a hit that turned out to be noise
    /// (real records may sit inside the span it claimed).
    pub(crate) fn rescan_after(&mut self, raw: &RawRecord<'_>) {
        self.rescan_after_binxml_at(raw.binxml_offset);
    }

    /// [`rescan_after`](Self::rescan_after) the record whose BinXML starts at `binxml_offset`.
    fn rescan_after_binxml_at(&mut self, binxml_offset: u64) {
        self.carve.start = binxml_offset - EVTX_RECORD_HEADER_SIZE as u64 + 1;
    }

    /// The record at `record_start` and the offset it ends at. A carved one must also end
    /// with the copy of its size.
    // Called once a record, and LLVM only just inlines it: a small change to the record header
    // parse made it a call, ~24 instructions a record (0.2% of rendering security_big_sample).
    #[inline(always)]
    fn record_at(
        &self,
        record_start: u64,
        carving: bool,
    ) -> std::result::Result<(RawRecord<'a>, u64), EvtxError> {
        let chunk = self.chunk;
        let record_header = RecordHeader::checked_at(chunk.data, record_start as usize)?;

        trace!(
            "Record id - {} header - {:?}",
            record_header.event_record_id, record_header
        );

        let binxml_data_size = record_header.binxml_size()?;

        trace!("Need to deserialize {} bytes of binxml", binxml_data_size);

        let binxml_start = record_start + EVTX_RECORD_HEADER_SIZE as u64;
        let binxml_end = binxml_start.saturating_add(binxml_data_size as u64);
        if binxml_end > chunk.data.len() as u64 {
            return Err(EvtxError::record(
                record_header.event_record_id,
                EvtxError::FailedToCreateRecordModel("record BinXML slice is out of bounds"),
            ));
        }

        if carving
            && bytes::read_u32_le(chunk.data, binxml_end as usize) != Some(record_header.size)
        {
            return Err(EvtxError::FailedToCreateRecordModel(
                "carved record size copy mismatch",
            ));
        }

        let raw = RawRecord {
            event_record_id: record_header.event_record_id,
            filetime: FileTime(record_header.filetime),
            binxml_offset: binxml_start,
            bytes: &chunk.data[binxml_start as usize..binxml_end as usize],
            recovered: carving,
        };
        Ok((raw, record_start + u64::from(record_header.size)))
    }
}

impl EvtxChunkHeader {
    /// The record IDs that the header says the chunk holds, first to last. `None` when the
    /// range is reversed (its first ID is after its last), which says nothing about the IDs:
    /// the chunks that carving writes for lone records have such a range, so that the parser
    /// never starts a log at them and takes any ID in them (see `crate::carve`).
    pub(crate) fn record_id_range(&self) -> Option<std::ops::RangeInclusive<u64>> {
        (self.first_event_record_id <= self.last_event_record_id)
            .then_some(self.first_event_record_id..=self.last_event_record_id)
    }

    /// Whether the header puts no record after the one at `offset`: its last record starts there
    /// or before, or its offset for that record is not before `live_end`, the end of the live
    /// area, and says nothing. A record with the last record ID ends the chunk's records only
    /// then: an earlier record can have that ID too.
    #[cold]
    pub(crate) fn has_no_record_after(&self, offset: u64, live_end: u64) -> bool {
        let last = u64::from(self.last_event_record_data_offset);
        offset >= last || last >= live_end
    }

    /// The offsets of the first template definition of each of the template table's 32
    /// buckets: 0 for an empty bucket.
    pub(crate) fn template_offsets(&self) -> &[u32; 32] {
        &self.template_offsets
    }

    pub(crate) fn is_lost(&self) -> bool {
        &self.magic != CHUNK_MAGIC
    }

    /// The header of a chunk that lost its own: no live records (the free space starts right
    /// after the header) and empty string and template tables.
    #[cold]
    fn lost(magic: [u8; 8]) -> EvtxChunkHeader {
        EvtxChunkHeader {
            first_event_record_number: 0,
            last_event_record_number: 0,
            first_event_record_id: 0,
            last_event_record_id: 0,
            header_size: 0,
            last_event_record_data_offset: 0,
            free_space_offset: EVTX_CHUNK_HEADER_SIZE as u32,
            events_checksum: 0,
            header_chunk_checksum: 0,
            flags: ChunkFlags::EMPTY,
            strings_offsets: [0; 64],
            template_offsets: [0; 32],
            magic,
        }
    }

    pub fn from_bytes(data: &[u8]) -> DeserializationResult<EvtxChunkHeader> {
        // We only parse the fixed header prefix; the rest of the chunk may be shorter in some
        // corrupted cases, but the header itself must be present.
        let _ = bytes::slice_r(data, 0, EVTX_CHUNK_HEADER_SIZE, "EVTX chunk header")?;

        let magic = bytes::read_array_r::<8>(data, 0, "chunk header magic")?;

        if &magic != CHUNK_MAGIC {
            return Err(DeserializationError::InvalidEvtxChunkMagic { magic });
        }

        let first_event_record_number =
            bytes::read_u64_le_r(data, 8, "chunk.first_event_record_number")?;
        let last_event_record_number =
            bytes::read_u64_le_r(data, 16, "chunk.last_event_record_number")?;
        let first_event_record_id = bytes::read_u64_le_r(data, 24, "chunk.first_event_record_id")?;
        let last_event_record_id = bytes::read_u64_le_r(data, 32, "chunk.last_event_record_id")?;

        let header_size = bytes::read_u32_le_r(data, 40, "chunk.header_size")?;
        let last_event_record_data_offset =
            bytes::read_u32_le_r(data, 44, "chunk.last_event_record_data_offset")?;
        let free_space_offset = bytes::read_u32_le_r(data, 48, "chunk.free_space_offset")?;
        let events_checksum = bytes::read_u32_le_r(data, 52, "chunk.events_checksum")?;

        let raw_flags = bytes::read_u32_le_r(data, 120, "chunk.flags")?;
        // Keep the bits evtx doesn't know, so that they show.
        let flags = ChunkFlags::from_bits_retain(raw_flags);

        let header_chunk_checksum = bytes::read_u32_le_r(data, 124, "chunk.header_chunk_checksum")?;

        // Offsets arrays: fixed sizes (64 + 32 u32s).
        let mut strings_offsets = [0_u32; 64];
        for (i, offset) in strings_offsets.iter_mut().enumerate() {
            *offset = bytes::read_u32_le_r(data, 128 + i * 4, "chunk.strings_offsets")?;
        }
        let mut template_offsets = [0_u32; 32];
        for (i, offset) in template_offsets.iter_mut().enumerate() {
            *offset = bytes::read_u32_le_r(data, 384 + i * 4, "chunk.template_offsets")?;
        }

        Ok(EvtxChunkHeader {
            first_event_record_number,
            last_event_record_number,
            first_event_record_id,
            last_event_record_id,
            header_size,
            last_event_record_data_offset,
            free_space_offset,
            events_checksum,
            header_chunk_checksum,
            flags,
            template_offsets,
            strings_offsets,
            magic,
        })
    }
}

/// Whether the CRC32 of a chunk's records, from the end of its header to its free space, is
/// the one its header gives. `chunk` can be cut short: then it does not match.
pub(crate) fn events_crc_matches(chunk: &[u8], header: &EvtxChunkHeader) -> bool {
    chunk
        .get(EVTX_CHUNK_HEADER_SIZE..header.free_space_offset as usize)
        .is_some_and(|records| checksum_ieee(records) == header.events_checksum)
}

/// How far a chunk's records follow each other from the end of its header (see [`verdict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Chain {
    /// Where the last of them starts. Their end when there is none, and when the events CRC32
    /// matches: the records are not walked then.
    pub(crate) last: usize,
    /// Where they end.
    pub(crate) end: usize,
    /// The record ID that the record there must have.
    pub(crate) next_id: u64,
    /// The size of the record there, when its magic is there and its size fits before the
    /// free space.
    pub(crate) cut_size: Option<usize>,
    /// Whether a record's magic is there, before the free space, with another record ID: as a
    /// record of another chunk has, where the pieces of two chunks of a log meet, and as the
    /// chunk's own record can have when it is cut before its record ID.
    pub(crate) other_record: bool,
}

/// What a chunk's bytes show about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Verdict {
    /// The bytes are the chunk that its header describes: its events CRC32 matches, or, when
    /// its flags say that it has no CRC32, its records follow each other from its header to
    /// its free space, from the first record ID to the last that the header names.
    pub(crate) proven: bool,
    /// Its events CRC32 matches: the header's `events_checksum` is the CRC32 of its records.
    pub(crate) crc32_matches: bool,
    /// How far its records follow each other: to the free space when its CRC32 matches.
    pub(crate) chain: Chain,
}

impl Verdict {
    /// Whether the chunk is cut short: not proven, and its records stop before its free space,
    /// as where its file goes on elsewhere.
    pub(crate) fn is_cut(&self, header: &EvtxChunkHeader) -> bool {
        !self.proven && self.chain.end < header.free_space_offset as usize
    }
}

/// What `chunk`'s bytes show about it (see [`Verdict`]). Its records are walked only when its
/// events CRC32 does not match: each whole record (see [`whole_record_end`]) right after the one
/// before, with the next record ID, up to the free space.
pub(crate) fn verdict(chunk: &[u8], header: &EvtxChunkHeader) -> Verdict {
    verdict_after_crc(chunk, header, events_crc_matches(chunk, header))
}

/// [`verdict`], when whether the events CRC32 of `chunk` matches is known already.
pub(crate) fn verdict_after_crc(
    chunk: &[u8],
    header: &EvtxChunkHeader,
    crc32_matches: bool,
) -> Verdict {
    let live_end = header.free_space_offset as usize;
    let last_id = header.last_event_record_id;
    if crc32_matches {
        return Verdict {
            proven: true,
            crc32_matches: true,
            chain: Chain {
                last: live_end,
                end: live_end,
                next_id: last_id.wrapping_add(1),
                cut_size: None,
                other_record: false,
            },
        };
    }
    let walk_end = live_end.min(chunk.len());
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    let mut last = at;
    let mut id = header.first_event_record_id;
    // Whether the walk reached the last record ID that the header names: it stops there, as
    // the next ID can be past `u64::MAX`.
    let mut all = false;
    while at < walk_end && !all && id <= last_id {
        match whole_record_end(chunk, at, walk_end, &(id..=id)) {
            Some(end) => {
                last = at;
                at = end;
                all = id == last_id;
                id = id.wrapping_add(1);
            }
            None => break,
        }
    }
    let record_there = chunk
        .get(at..)
        .filter(|rest| at < live_end && rest.starts_with(EVTX_RECORD_MAGIC));
    let cut_size = record_there
        .and_then(|record| bytes::read_u32_le(record, 4))
        .map(|size| size as usize)
        .filter(|&size| size >= EVTX_RECORD_HEADER_SIZE + 4 && size <= live_end.saturating_sub(at));
    let other_record = record_there
        .and_then(|record| bytes::read_u64_le(record, 8))
        .is_some_and(|there| there != id);
    let chain = Chain {
        last,
        end: at,
        next_id: id,
        cut_size,
        other_record,
    };
    Verdict {
        proven: header.flags.contains(ChunkFlags::NO_CRC32) && at == live_end && all,
        crc32_matches: false,
        chain,
    }
}

/// The CRC32 of a chunk's header, the one its `header_chunk_checksum` holds: bytes 0..120 and
/// 128..512 of the chunk.
pub(crate) fn chunk_header_crc(chunk: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&chunk[..120]);
    hasher.update(&chunk[128..EVTX_CHUNK_HEADER_SIZE]);
    hasher.finalize()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ensure_env_logger_initialized;
    use crate::evtx_parser::EVTX_CHUNK_SIZE;
    use crate::evtx_parser::EVTX_FILE_HEADER_SIZE;

    #[test]
    fn test_parses_evtx_chunk_header() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let chunk_header =
            &evtx_file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_HEADER_SIZE];

        let chunk_header = EvtxChunkHeader::from_bytes(chunk_header).unwrap();

        let expected = EvtxChunkHeader {
            first_event_record_number: 1,
            last_event_record_number: 91,
            first_event_record_id: 1,
            last_event_record_id: 91,
            header_size: 128,
            last_event_record_data_offset: 64928,
            free_space_offset: 65376,
            events_checksum: 4_252_479_141,
            header_chunk_checksum: 978_805_790,
            flags: ChunkFlags::EMPTY,
            strings_offsets: [0_u32; 64],
            template_offsets: [0_u32; 32],
            magic: *CHUNK_MAGIC,
        };

        assert_eq!(
            chunk_header.first_event_record_number,
            expected.first_event_record_number
        );
        assert_eq!(
            chunk_header.last_event_record_number,
            expected.last_event_record_number
        );
        assert_eq!(
            chunk_header.first_event_record_id,
            expected.first_event_record_id
        );
        assert_eq!(
            chunk_header.last_event_record_id,
            expected.last_event_record_id
        );
        assert_eq!(chunk_header.header_size, expected.header_size);
        assert_eq!(
            chunk_header.last_event_record_data_offset,
            expected.last_event_record_data_offset
        );
        assert_eq!(chunk_header.free_space_offset, expected.free_space_offset);
        assert_eq!(chunk_header.events_checksum, expected.events_checksum);
        assert_eq!(
            chunk_header.header_chunk_checksum,
            expected.header_chunk_checksum
        );
        assert_eq!(chunk_header.strings_offsets.len(), 64);
        assert_eq!(chunk_header.template_offsets.len(), 32);
    }

    #[test]
    fn test_validate_checksum() {
        ensure_env_logger_initialized();
        let evtx_file = include_bytes!("../samples/security.evtx");
        let chunk_data =
            evtx_file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE].to_vec();

        let chunk = EvtxChunkData::new(chunk_data, false).unwrap();
        assert!(chunk.validate_checksum());
    }

    #[test]
    fn checksum_errors_say_which_check_failed() {
        let file = include_bytes!("../samples/security.evtx");
        let original = &file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE];
        let stored =
            |data: &[u8], at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
        let error = |data| {
            EvtxChunkData::new(data, true)
                .err()
                .expect("a checksum error")
        };
        for offset in [0, 511, EVTX_CHUNK_SIZE as u32 + 1, u32::MAX] {
            let mut data = original.to_vec();
            data[48..52].copy_from_slice(&offset.to_le_bytes());
            // The header's CRC32 covers the free space offset and is checked first.
            let computed = EvtxChunkData::new(data.clone(), false)
                .unwrap()
                .header_crc();
            let err = error(data.clone());
            assert!(
                matches!(err, ChunkError::InvalidChunkHeaderChecksum { expected, found }
                    if expected == stored(&data, 124) && found == computed),
                "{err:?}"
            );

            // With a valid header CRC32, the offset must fail without slicing the records.
            data[124..128].copy_from_slice(&computed.to_le_bytes());
            let err = error(data);
            assert!(
                matches!(err, ChunkError::InvalidFreeSpaceOffset { offset: found } if found == offset),
                "{err:?}"
            );
        }

        let mut data = original.to_vec();
        data[EVTX_CHUNK_HEADER_SIZE] ^= 1;
        let records = &data[EVTX_CHUNK_HEADER_SIZE..stored(&data, 48) as usize];
        let (expected, found) = (stored(&data, 52), checksum_ieee(records));
        let err = error(data.clone());
        assert!(
            matches!(err, ChunkError::InvalidChunkChecksum { expected: e, found: f }
                if e == expected && f == found),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            format!("chunk data CRC32 invalid (stored {expected:#010x}, computed {found:#010x})")
        );
    }

    #[test]
    fn unknown_chunk_flags_are_kept() {
        let file = include_bytes!("../samples/security.evtx");
        let mut header =
            file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_HEADER_SIZE].to_vec();
        header[120..124].copy_from_slice(&0x8001_u32.to_le_bytes());
        let header = EvtxChunkHeader::from_bytes(&header).unwrap();
        assert_eq!(header.flags.bits(), 0x8001);
        assert!(header.flags.contains(ChunkFlags::DIRTY));
    }

    #[test]
    fn test_iter_ends_cleanly_when_chunk_header_offsets_are_too_large() {
        ensure_env_logger_initialized();

        let evtx_file = include_bytes!("../samples/security.evtx");
        let chunk_data =
            evtx_file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE].to_vec();

        // Parse once to get a baseline count.
        let mut baseline = EvtxChunkData::new(chunk_data.clone(), false).unwrap();
        let settings = Arc::new(ParserSettings::new());
        let baseline_count = {
            let mut chunk = baseline.parse(Arc::clone(&settings)).unwrap();
            chunk
                .iter()
                .try_fold(0usize, |acc, record| record.map(|_| acc + 1))
                .unwrap()
        };

        // Now simulate a broken chunk header like in issue #197: `last_event_record_id` and
        // `free_space_offset` are larger than the actual number of records/data.
        let mut corrupted = EvtxChunkData::new(chunk_data, false).unwrap();
        corrupted.header.last_event_record_id =
            corrupted.header.last_event_record_id.saturating_add(100);
        corrupted.header.free_space_offset = EVTX_CHUNK_SIZE as u32;

        let corrupted_count = {
            let mut chunk = corrupted.parse(settings).unwrap();
            chunk
                .iter()
                .try_fold(0usize, |acc, record| record.map(|_| acc + 1))
                .unwrap()
        };

        assert_eq!(corrupted_count, baseline_count);
    }

    #[test]
    fn records_render_the_same_with_a_damaged_string_table() {
        let (original, _) = security_chunk();
        let render = |data: &[u8]| -> Vec<String> {
            let mut chunk_data = EvtxChunkData::new(data.to_vec(), false).unwrap();
            let mut chunk = chunk_data.parse(Arc::new(ParserSettings::new())).unwrap();
            chunk
                .iter()
                .map(|record| record.unwrap().into_xml().unwrap().data)
                .collect()
        };
        let expected = render(&original);
        assert_eq!(expected.len(), 91);

        // Every bucket of the string table points past the end of the chunk, at a name cut off
        // by it, or at the first record instead of a name. The records name their strings by
        // offset, so they still resolve.
        for bad_offset in [
            u32::MAX,
            EVTX_CHUNK_SIZE as u32 - 3,
            EVTX_CHUNK_HEADER_SIZE as u32,
        ] {
            let mut data = original.clone();
            let mut buckets = 0;
            for bucket in data[128..384].as_chunks_mut::<4>().0 {
                if *bucket != [0; 4] {
                    bucket.copy_from_slice(&bad_offset.to_le_bytes());
                    buckets += 1;
                }
            }
            assert!(buckets > 0);
            assert_eq!(render(&data), expected);
        }
    }

    #[test]
    fn the_string_table_is_read_from_the_data_the_chunk_was_made_with() {
        let (data, _) = security_chunk();
        let header = EvtxChunkHeader::from_bytes(&data[..EVTX_CHUNK_HEADER_SIZE]).unwrap();
        let bucket = *header.strings_offsets.iter().find(|&&o| o > 0).unwrap();
        let mut chunk = EvtxChunk::new(&data, &header, Arc::new(ParserSettings::new())).unwrap();
        chunk.string_cache = LazyStringCache::with_eager(&data, &header.strings_offsets, false);

        // The public fields can point elsewhere before the table is first read.
        let zeros = vec![0; data.len()];
        let mut other = EvtxChunkHeader::from_bytes(&data[..EVTX_CHUNK_HEADER_SIZE]).unwrap();
        other.strings_offsets = [0; 64];
        chunk.data = &zeros;
        chunk.header = &other;

        let expected = crate::string_cache::StringCache::populate(&data, &header.strings_offsets);
        assert_eq!(
            chunk.string_cache.get_cached_string(bucket).unwrap(),
            expected.get_cached_string(bucket).unwrap()
        );
    }

    /// Chunk 0 of security.evtx (records 1 to 91), and the offset of each record by ID.
    pub(crate) fn security_chunk() -> (Vec<u8>, Vec<usize>) {
        let file = include_bytes!("../samples/security.evtx");
        let data = file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE].to_vec();
        let mut offsets = vec![0, EVTX_CHUNK_HEADER_SIZE];
        for id in 1..91 {
            let size = bytes::read_u32_le(&data, offsets[id] + 4).unwrap();
            offsets.push(offsets[id] + size as usize);
        }
        (data, offsets)
    }

    /// Gives the record at `at` in a chunk the record ID `id`.
    pub(crate) fn set_record_id(data: &mut [u8], at: usize, id: u64) {
        data[at + 8..at + 16].copy_from_slice(&id.to_le_bytes());
    }

    #[test]
    fn a_verdict_stops_at_a_last_record_id_of_u64_max() {
        let (mut data, offsets) = security_chunk();
        data[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        data[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        set_record_id(&mut data, offsets[1], u64::MAX);
        let header = EvtxChunkHeader::from_bytes(&data).unwrap();
        let verdict = verdict(&data, &header);
        assert!(!verdict.proven);
        assert_eq!(verdict.chain.end, offsets[2]);
        assert_eq!(verdict.chain.next_id, 0);
        // Without CRC32s, a chunk whose free space follows that record is proven.
        data[48..52].copy_from_slice(&(offsets[2] as u32).to_le_bytes());
        data[120..124].copy_from_slice(&ChunkFlags::NO_CRC32.bits().to_le_bytes());
        let header = EvtxChunkHeader::from_bytes(&data).unwrap();
        assert!(verdict_after_crc(&data, &header, false).proven);
    }

    /// The raw records of a chunk: `(ID, recovered)` for each, `None` for an error.
    fn raw_records(data: Vec<u8>, recover: bool) -> Vec<Option<(u64, bool)>> {
        let mut chunk_data = EvtxChunkData::new(data, false).unwrap();
        let settings = Arc::new(ParserSettings::new().recover_records(recover));
        let chunk = chunk_data.parse(settings).unwrap();
        chunk
            .iter_raw()
            .map(|raw| raw.ok().map(|raw| (raw.event_record_id, raw.recovered)))
            .collect()
    }

    fn live(ids: std::ops::RangeInclusive<u64>) -> impl Iterator<Item = Option<(u64, bool)>> {
        ids.map(|id| Some((id, false)))
    }

    #[test]
    fn walk_resyncs_past_a_corrupt_record() {
        let (mut data, at) = security_chunk();
        data[at[30]] = b'X';
        let expected: Vec<_> = live(1..=29).chain([None]).chain(live(31..=91)).collect();
        assert_eq!(raw_records(data.clone(), false), expected);
        assert_eq!(raw_records(data, true), expected);
    }

    #[test]
    fn walk_resyncs_past_zeroed_records() {
        let (mut data, at) = security_chunk();
        data[at[30]..at[41]].fill(0);
        let expected: Vec<_> = live(1..=29).chain([None]).chain(live(41..=91)).collect();
        assert_eq!(raw_records(data.clone(), false), expected);
        assert_eq!(raw_records(data, true), expected);
    }

    #[test]
    fn walk_resyncs_on_records_in_the_chunk_header_range_only() {
        // Record 31 now has an ID from another pass of the log over the chunk.
        let (mut data, at) = security_chunk();
        data[at[30]] = b'X';
        set_record_id(&mut data, at[31], 1000);
        let before = || live(1..=29).chain([None]);
        assert_eq!(
            raw_records(data.clone(), false),
            before().chain(live(32..=91)).collect::<Vec<_>>()
        );
        assert_eq!(
            raw_records(data, true),
            before()
                .chain([Some((1000, true))])
                .chain(live(32..=91))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn walk_resyncs_on_records_up_to_the_last_records_offset_only() {
        // The chunk header puts its last record at record 35's offset.
        let (mut data, at) = security_chunk();
        data[44..48].copy_from_slice(&(at[35] as u32).to_le_bytes());
        data[at[36]] = b'X';
        let before = || live(1..=35).chain([None]);
        assert_eq!(
            raw_records(data.clone(), false),
            before().collect::<Vec<_>>()
        );
        assert_eq!(
            raw_records(data, true),
            before()
                .chain((37..=91).map(|id| Some((id, true))))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn walk_goes_on_past_an_earlier_record_with_the_last_records_id() {
        let (mut data, at) = security_chunk();
        set_record_id(&mut data, at[10], 91);
        let expected: Vec<_> = live(1..=9)
            .chain(live(91..=91))
            .chain(live(11..=91))
            .collect();
        assert_eq!(raw_records(data.clone(), false), expected);
        assert_eq!(raw_records(data.clone(), true), expected);

        // An offset of the last record past the live area says nothing: the ID ends the walk.
        data[44..48].copy_from_slice(&u32::MAX.to_le_bytes());
        let ten: Vec<_> = live(1..=9).chain(live(91..=91)).collect();
        assert_eq!(raw_records(data, false), ten);
    }

    /// The BinXML window of record `id`, the first with that ID.
    fn window(data: &[u8], id: u64) -> std::ops::Range<usize> {
        let mut chunk_data = EvtxChunkData::new(data.to_vec(), false).unwrap();
        let chunk = chunk_data.parse(Arc::new(ParserSettings::new())).unwrap();
        let mut records = chunk.iter_raw().map(Result::unwrap);
        let raw = records.find(|raw| raw.event_record_id == id).unwrap();
        let start = raw.binxml_offset as usize;
        start..start + raw.bytes.len()
    }

    #[test]
    fn a_too_large_size_does_not_hide_the_next_records() {
        // The size of record 30 runs to the start of record `to`, and `add` bytes further.
        for (to, add) in [(32, 0), (36, 0), (31, 16), (33, 40)] {
            let (mut data, at) = security_chunk();
            let size = (at[to] - at[30]) as u32 + add;
            data[at[30] + 4..at[30] + 8].copy_from_slice(&size.to_le_bytes());
            let expected: Vec<_> = live(1..=91).collect();
            assert_eq!(raw_records(data.clone(), false), expected, "{to}+{add}");
            assert_eq!(raw_records(data.clone(), true), expected, "{to}+{add}");
            assert_eq!(window(&data, 30), at[30] + 24..at[31], "{to}+{add}");
        }
    }

    /// A whole record of 32 bytes with the record ID `id`.
    fn small_record(id: u64) -> [u8; 32] {
        let mut record = [0; 32];
        record[..4].copy_from_slice(EVTX_RECORD_MAGIC);
        record[4] = 32;
        set_record_id(&mut record, 0, id);
        record[28] = 32;
        record
    }

    #[test]
    fn a_damaged_copy_of_the_size_alone_changes_nothing() {
        // Record 40 holds a whole record of its own: a stale one by its ID, or a live one.
        for inner_id in [1000, 5] {
            let (mut data, at) = security_chunk();
            data[at[40] + 100..at[40] + 132].copy_from_slice(&small_record(inner_id));
            let header = EvtxChunkHeader::from_bytes(&data).unwrap();
            for end in [at[31], at[41], header.free_space_offset as usize] {
                data[end - 1] = b'X';
            }
            let expected: Vec<_> = live(1..=91).collect();
            assert_eq!(raw_records(data.clone(), false), expected, "{inner_id}");
            assert_eq!(raw_records(data.clone(), true), expected, "{inner_id}");
            assert_eq!(window(&data, 40), at[40] + 24..at[41] - 4, "{inner_id}");
        }
    }

    #[test]
    fn a_record_magic_before_the_copy_of_the_size_changes_nothing() {
        // The bytes before the copy of a record's size are padding, and hold what the chunk
        // held there before. Record 40 also holds a whole record, and record 41 is damaged.
        let (mut data, at) = security_chunk();
        data[at[40] + 100..at[40] + 132].copy_from_slice(&small_record(5));
        data[at[41] - 8..at[41] - 4].copy_from_slice(EVTX_RECORD_MAGIC);
        data[at[41]] = b'X';
        let expected: Vec<_> = live(1..=40).chain([None]).chain(live(42..=91)).collect();
        assert_eq!(raw_records(data.clone(), false), expected);
        assert_eq!(raw_records(data.clone(), true), expected);
        assert_eq!(window(&data, 40), at[40] + 24..at[41] - 4);
    }

    /// Moves record `id` 8 bytes back, over the end of the record before it.
    fn move_back(data: &mut [u8], at: &[usize], id: usize) {
        data.copy_within(at[id]..at[id + 1], at[id] - 8);
    }

    #[test]
    fn a_record_over_the_end_of_another_is_read() {
        // Record 31 has the size of record 30, so its size looks like the copy at the end of
        // record 30. Record 33 has another size than record 32.
        for id in [31, 33] {
            let (mut data, at) = security_chunk();
            move_back(&mut data, &at, id);
            let expected: Vec<_> = live(1..=id as u64)
                .chain([None])
                .chain(live(id as u64 + 1..=91))
                .collect();
            assert_eq!(raw_records(data.clone(), false), expected);
            assert_eq!(raw_records(data.clone(), true), expected);
            assert_eq!(window(&data, id as u64 - 1), at[id - 1] + 24..at[id] - 8);
        }
    }

    #[test]
    fn a_stale_record_over_the_end_of_a_live_one_is_carved() {
        let (mut data, at) = security_chunk();
        set_record_id(&mut data, at[31], 1000);
        move_back(&mut data, &at, 31);
        assert_eq!(window(&data, 30), at[30] + 24..at[31] - 8);
        let before = || live(1..=30).chain([None]);
        assert_eq!(
            raw_records(data.clone(), false),
            before().chain(live(32..=91)).collect::<Vec<_>>()
        );
        assert_eq!(
            raw_records(data, true),
            before()
                .chain([Some((1000, true))])
                .chain(live(32..=91))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn walk_follows_record_sizes_whatever_the_ids() {
        // Only the resync checks IDs: record 40, which record 39 leads to, stays live with an
        // ID from another pass of the log over the chunk, as in libevtx.
        let (mut data, at) = security_chunk();
        data[at[30]] = b'X';
        set_record_id(&mut data, at[40], 1000);
        let expected: Vec<_> = live(1..=29)
            .chain([None])
            .chain(live(31..=39))
            .chain([Some((1000, false))])
            .chain(live(41..=91))
            .collect();
        assert_eq!(raw_records(data.clone(), false), expected);
        assert_eq!(raw_records(data, true), expected);
    }
}
