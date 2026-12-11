//! Chunks split across fragments of their file.
//!
//! A log on a volume is often fragmented: its clusters are in more than one run, so a chunk can
//! start in one place of the source and go on in another, at a cluster boundary. The scan carves
//! such a chunk up to the break: its records stop there. Such a chunk is a cut chunk: its events
//! CRC32 does not match, and its records, which follow each other from the end of its header
//! with record IDs that count up by one, stop before its free space.
//!
//! The rest of a cut chunk is looked for once the scan is done, only for cut chunks. The record
//! that the break cuts in two says where the next record starts in the chunk, and that record's
//! ID is the next one: so the piece of the source that goes on with the chunk holds a record
//! with that ID at that place.
//!
//! - In a chunk stored as it is, the next record is a lone record (see [`super::lone`]), at the
//!   place where the piece starts plus how far into it the record is. The piece starts at a
//!   512-byte sector of the chunk, after the record before the break. Each such place is tried.
//!   When the break cuts the chunk's last record, there is no next record: the next chunk of
//!   the log, the one whose first record ID is one more than this chunk's last, starts right
//!   after the chunk when the file goes on there, so the piece is looked for before it.
//! - In a chunk that NTFS compressed, a fragment ends between compression units or inside one.
//!   The scan notes each place, at a 512-byte sector outside the chunks whose events CRC32
//!   matches, where a compressed unit could start (see [`compressed::unit_start`]). Each is
//!   decoded once, one 4 KiB sub-block after the other up to the first that holds a record,
//!   and the record IDs in that sub-block of the cut chunks are kept. A unit that holds the
//!   next record at the place that the cut chunk's next unit would hold it goes on with the
//!   chunk. When the break is inside a unit (the one where the cut record starts, or one that
//!   the rest of that record would be in), a unit after it is found the same way, by a record
//!   past the break, or else the unit where the next chunk of the log starts is taken. The end
//!   of the broken unit is then looked for in the clusters before that unit: the sub-blocks of
//!   the units from the break on must end where it starts.
//! - A piece found this way can itself end before the chunk does: the search then goes on from
//!   the new break, up to 8 pieces.
//!
//! A chunk put together this way is kept only when it is proven: its events CRC32 matches the
//! bytes put together. A chunk whose flags say that it has no CRC32 is proven when its records
//! follow each other from its header to its free space, with each record ID one more than the
//! one before, from the first to the last that its header names. Nothing else is taken for
//! proof: a chunk whose events CRC32 is wrong (stale, as in a log that was not closed) is not
//! put together, as a piece that fits its records but not its CRC32 could be another chunk's.
//! A chunk put together is kept up to its free space: its slack is not. Its cut copies, and the
//! lone records in the part of it that the scan carved, are dropped: they are its records. A
//! cut chunk that is not put together keeps its records up to the break, as before, and the
//! lone records after it are kept.
//!
//! Limits: a chunk stored as it is is put together only from lone records, so not when
//! [`super::CarveOptions::lone_records`] turns them off, nor when the record after the break
//! is not one (it does not hold up alone). A compressed chunk is put together only when the
//! units after the break hold LZNT1 data: a unit stored as it is holds no index entry. A chunk
//! is not put together when each break needs a piece of the source that holds none of its
//! records' starts and no next chunk follows it. The pieces must start at a cluster boundary
//! of the chunk: a 512-byte sector for a raw one, a cluster of the cluster size of a compressed
//! one.
//!
//! The search has a budget: the decoding that a source is allowed (see the
//! [module docs](super)), and a few dozen joins for each cut chunk.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::ops::{Range, RangeInclusive};

use super::compressed::{self, Layout, first_unit_len, unit_end};
use super::lone::{self, FoundRecord};
use super::lznt1::{self, CLUSTERS_PER_UNIT, Clusters, Prefix, SUB_BLOCK_SIZE, Units};
use super::{Carved, Found, Source, chunk_identity, read_or_zero};
use crate::evtx_chunk::{ChunkFlags, EVTX_CHUNK_HEADER_SIZE, EvtxChunkHeader, events_crc_matches};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC, whole_record_end};
use crate::utils::bytes;

/// A sector: fragments of a file start and end at cluster boundaries, which are sectors.
const SECTOR: usize = 512;
/// How many pieces of the source a chunk is put together from, at most.
const MAX_FRAGMENTS: usize = 8;
/// How many ways of putting a cut chunk together are decoded or checked, at most.
const MAX_TRIES: usize = 64;
/// How many places that may go on with a cut chunk are looked at for each record ID.
const MAX_PLACES: usize = 16;
/// How many record IDs past a break are looked up to find the unit after a broken one.
const IDS_AFTER_BREAK: u64 = 1024;
/// How many records in the units that may go on with a cut chunk are kept, at most.
const MAX_INDEXED: usize = 1 << 20;
/// How many places where a compression unit could start the scan keeps, at most.
pub(super) const MAX_UNIT_STARTS: usize = 1 << 22;

/// A chunk put together from pieces of the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Fragmented {
    /// The pieces of the source whose bytes, one after the other, are the chunk's: as they are
    /// for a chunk stored as it is, its LZNT1 data for a compressed one.
    pub(super) extents: Vec<Range<u64>>,
    /// How those bytes decode, for a compressed chunk.
    pub(super) layout: Option<Layout>,
}

impl Fragmented {
    /// How many bytes the pieces hold.
    pub(super) fn len(&self) -> usize {
        self.extents
            .iter()
            .map(|extent| (extent.end - extent.start) as usize)
            .sum()
    }

    /// Reads the bytes of the pieces, one after the other, into `buf`: zeros where they can't
    /// be read.
    pub(super) fn read<R: Read + Seek>(&self, source: &mut R, buf: &mut Vec<u8>) {
        buf.clear();
        buf.resize(self.len(), 0);
        let mut at = 0;
        for extent in &self.extents {
            let len = (extent.end - extent.start) as usize;
            let _ = read_or_zero(source, extent.start, &mut buf[at..at + len]);
            at += len;
        }
    }

    /// The chunk, 64 KiB, of which the first `held` bytes are its own and the rest zeros.
    /// `input` is a buffer for the bytes of the pieces.
    pub(super) fn chunk<R: Read + Seek>(
        &self,
        source: &mut R,
        held: usize,
        input: &mut Vec<u8>,
        chunk: &mut Vec<u8>,
    ) {
        self.read(source, input);
        chunk.clear();
        chunk.resize(EVTX_CHUNK_SIZE, 0);
        match self.layout {
            None => {
                let len = input.len().min(EVTX_CHUNK_SIZE);
                chunk[..len].copy_from_slice(&input[..len]);
            }
            Some(mut layout) => {
                layout.decode(input, self.extents[0].start, &mut Prefix::default(), chunk);
            }
        }
        chunk[held.min(EVTX_CHUNK_SIZE)..].fill(0);
    }
}

/// How far the records of a chunk follow each other from the end of its header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Chain {
    /// Where they end.
    pub(super) end: usize,
    /// The record ID that the record there must have.
    pub(super) next_id: u64,
    /// The size of the record there, when its magic is there and its size fits in the chunk.
    pub(super) cut_size: Option<usize>,
}

/// How far the records of `chunk` follow each other from the end of its header: each whole (its
/// magic, its size at both ends, a timestamp that reads), right after the one before, with the
/// next record ID, up to the free space.
pub(super) fn chain(chunk: &[u8], header: &EvtxChunkHeader) -> Chain {
    let live_end = (header.free_space_offset as usize).min(chunk.len());
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    let mut id = header.first_event_record_id;
    while at < live_end && id <= header.last_event_record_id {
        match whole_record_end(chunk, at, live_end, &(id..=id)) {
            Some(end) => {
                at = end;
                id += 1;
            }
            None => break,
        }
    }
    let cut_size = chunk
        .get(at..)
        .filter(|rest| rest.starts_with(EVTX_RECORD_MAGIC))
        .and_then(|_| bytes::read_u32_le(chunk, at + 4))
        .map(|size| size as usize)
        .filter(|&size| {
            size >= EVTX_RECORD_HEADER_SIZE + 4
                && at + size <= header.free_space_offset as usize
                && at + size <= EVTX_CHUNK_SIZE
        });
    Chain {
        end: at,
        next_id: id,
        cut_size,
    }
}

/// Whether `chunk` holds the records that its header describes: its events CRC32 matches, or, if
/// its flags say that it has no CRC32, all of its records follow each other (see [`chain`]) from
/// its header to its free space, from the first record ID to the last that the header names.
pub(super) fn proven(chunk: &[u8], header: &EvtxChunkHeader) -> bool {
    if header.flags.contains(ChunkFlags::NO_CRC32) {
        let chain = chain(chunk, header);
        chain.end == header.free_space_offset as usize
            && chain.next_id == header.last_event_record_id.wrapping_add(1)
    } else {
        events_crc_matches(chunk, header)
    }
}

/// Whether `chunk` is cut: it is not [`proven`], and its records stop before its free space.
pub(super) fn is_cut(chunk: &[u8], header: &EvtxChunkHeader) -> bool {
    !proven(chunk, header) && chain(chunk, header).end < header.free_space_offset as usize
}

/// A record found in what a compression unit decodes to: in the first of its sub-blocks that
/// holds a record's magic.
#[derive(Debug, Clone, Copy)]
struct UnitRecord {
    /// Where the unit starts in the source.
    unit: u64,
    /// Where the record starts in what the unit decodes to.
    offset: usize,
}

/// What putting cut chunks together uses.
struct Search<'s, R> {
    source: &'s mut R,
    source_len: u64,
    /// The records of the cut chunks in units that may go on with them, by record ID.
    units: HashMap<u64, Vec<UnitRecord>>,
    /// The lone records of the cut chunks, by record ID: where they are in the source.
    lone: HashMap<u64, Vec<u64>>,
    /// The chunks that may come after the cut chunks in their log, by their first record ID:
    /// where they start in the source, and whether they are compressed.
    next_chunks: HashMap<u64, Vec<(u64, bool)>>,
    budget: &'s mut u64,
    /// How many joins are left for the chunk being put together.
    tries: usize,
}

impl<R: Read + Seek> Search<'_, R> {
    /// The bytes of the source at `offset`, up to `len` of them: fewer where it ends, zeros
    /// where they can't be read.
    fn read(&mut self, offset: u64, len: usize) -> Vec<u8> {
        let len = (self.source_len.saturating_sub(offset)).min(len as u64) as usize;
        let mut buf = vec![0u8; len];
        let _ = read_or_zero(self.source, offset, &mut buf);
        buf
    }

    /// Takes `cost` from the budget, without a try. False when it is spent.
    fn charge(&mut self, cost: u64) -> bool {
        if *self.budget < cost {
            return false;
        }
        *self.budget -= cost;
        true
    }

    /// Takes `cost` from the budget, and a try. False when either is spent.
    fn spend(&mut self, cost: usize) -> bool {
        if self.tries == 0 || *self.budget < cost as u64 {
            return false;
        }
        self.tries -= 1;
        *self.budget -= cost as u64;
        true
    }
}

/// What [`reassemble`] did.
#[derive(Debug, Default)]
pub(super) struct Reassembled {
    /// The chunks put together, by their index in [`Source::Fragments`].
    pub(super) fragments: Vec<Fragmented>,
    /// How many cut chunks were dropped: copies of a chunk that the source holds whole.
    pub(super) copies: usize,
}

/// Puts together the cut chunks of `found`, where the source proves how (see the
/// [module docs](self)): each one that is, is read from its pieces from then on. Drops a cut
/// chunk that is a copy of another chunk found, put together or whole. `lone` are the lone
/// records found.
pub(super) fn reassemble<R: Read + Seek>(
    source: &mut R,
    source_len: u64,
    found: &mut Found,
    lone: &[FoundRecord],
) -> Reassembled {
    let mut cut = std::mem::take(&mut found.cut);
    cut.sort_unstable();
    cut.dedup();
    let units = std::mem::take(&mut found.unit_starts);
    let mut done = Reassembled::default();
    if cut.is_empty() {
        return done;
    }
    let mut budget = found.budget;
    // The record IDs that the cut chunks want, compressed and not.
    let mut wanted: [Vec<RangeInclusive<u64>>; 2] = [Vec::new(), Vec::new()];
    let mut chunks = Vec::with_capacity(cut.len());
    let mut input = Vec::new();
    for &index in &cut {
        let carved = found.chunks[index];
        let offset = found.offsets[index];
        let chunk = carved_chunk(source, offset, carved, &mut input);
        let Ok(header) = EvtxChunkHeader::from_bytes(&chunk) else {
            continue;
        };
        if !is_cut(&chunk, &header) {
            continue;
        }
        if let Some(ids) = header.record_id_range() {
            let compressed = matches!(carved.source, Source::Lznt1(_));
            wanted[usize::from(compressed)].push(ids);
        }
        chunks.push(index);
    }
    let [raw_ids, compressed_ids] = wanted.map(merge);
    let mut search = Search {
        source,
        source_len,
        units: HashMap::new(),
        lone: HashMap::new(),
        next_chunks: HashMap::new(),
        budget: &mut budget,
        tries: 0,
    };
    if !compressed_ids.is_empty() {
        search.units = index_units(&mut search, &units, &compressed_ids);
    }
    drop(units);
    let after_cut: Vec<u64> = {
        let mut ids: Vec<u64> = raw_ids
            .iter()
            .chain(&compressed_ids)
            .map(|ids| ids.end().wrapping_add(1))
            .collect();
        ids.sort_unstable();
        ids
    };
    for &(first_id, offset, compressed) in &found.first_ids {
        if after_cut.binary_search(&first_id).is_ok() {
            search
                .next_chunks
                .entry(first_id)
                .or_default()
                .push((offset, compressed));
        }
    }
    for record in lone {
        let id = record.event_record_id();
        if in_ranges(&raw_ids, id) {
            search.lone.entry(id).or_default().push(record.offset());
        }
    }

    let mut dropped = vec![false; found.chunks.len()];
    let mut chunk = Vec::new();
    for index in chunks {
        let carved = found.chunks[index];
        let offset = found.offsets[index];
        let old = carved_chunk(search.source, offset, carved, &mut input);
        let Ok(header) = EvtxChunkHeader::from_bytes(&old) else {
            continue;
        };
        // A copy of a chunk that the source holds whole adds nothing: its records up to the
        // cut are that chunk's.
        let whole = chunk_identity(&old, &header, true);
        if let Some(&twin) = found.seen.get(&whole)
            && twin != index
        {
            let end = chain(&old, &header).end;
            let twin_chunk = carved_chunk(
                search.source,
                found.offsets[twin],
                found.chunks[twin],
                &mut input,
            );
            if twin_chunk[..end] == old[..end] && proven(&twin_chunk, &header) {
                log::debug!(
                    "carving: the cut chunk at offset {offset} is a copy of the chunk at offset {}",
                    found.offsets[twin]
                );
                dropped[index] = true;
                done.copies += 1;
                continue;
            }
        }
        search.tries = MAX_TRIES;
        let put_together = match carved.source {
            Source::Raw => put_raw(&mut search, offset, &old, &header),
            Source::Lznt1(layout) => put_compressed(&mut search, offset, layout, &header),
            Source::Fragments(_) => None,
        };
        let Some(fragmented) = put_together else {
            continue;
        };
        let held = header.free_space_offset as usize;
        fragmented.chunk(search.source, held, &mut input, &mut chunk);
        if !proven(&chunk, &header) {
            // The source changed since it was read.
            continue;
        }
        log::info!(
            "carving: the chunk at offset {offset} is put together from {} pieces of the source: {:?}",
            fragmented.extents.len(),
            fragmented.extents
        );
        let identity = chunk_identity(&chunk, &header, true);
        match found.seen.get(&identity) {
            Some(&twin) if twin != index => {
                log::debug!(
                    "carving: the chunk put together at offset {offset} is a copy of the chunk \
                     at offset {}",
                    found.offsets[twin]
                );
                dropped[index] = true;
                done.copies += 1;
            }
            _ => {
                found.seen.remove(&chunk_identity(&old, &header, false));
                found.seen.insert(identity, index);
                let number = done.fragments.len();
                found.chunks[index] = Carved {
                    held,
                    source: Source::Fragments(number),
                };
                if let Some(table) = found.tables.get_mut(index) {
                    *table = lone::CarvedChunk {
                        offset,
                        end: fragmented
                            .extents
                            .last()
                            .map_or(offset, |extent| extent.end),
                        decoded: None,
                        fragmented: Some((fragmented.clone(), held)),
                        ids: header.record_id_range(),
                        templates: lone::template_table(&chunk, &header),
                    };
                }
                done.fragments.push(fragmented);
            }
        }
    }
    found.budget = budget;
    if dropped.contains(&true) {
        let mut keep = dropped.iter().map(|dropped| !dropped);
        found.offsets.retain(|_| keep.next().unwrap_or(true));
        let mut keep = dropped.iter().map(|dropped| !dropped);
        found.chunks.retain(|_| keep.next().unwrap_or(true));
        let mut keep = dropped.iter().map(|dropped| !dropped);
        found.tables.retain(|_| keep.next().unwrap_or(true));
    }
    done
}

/// The lone records of `found`, without those in bytes that a cut chunk that was not put
/// together holds (see [`Found::held_back`]).
pub(super) fn keep_lone(found: &Found, mut lone: Vec<FoundRecord>) -> Vec<FoundRecord> {
    if found.held_back.is_empty() {
        return lone;
    }
    let reassembled: HashSet<u64> = found
        .offsets
        .iter()
        .zip(&found.chunks)
        .filter(|(_, chunk)| matches!(chunk.source, Source::Fragments(_)))
        .map(|(&offset, _)| offset)
        .collect();
    let mut held: Vec<Range<u64>> = found
        .held_back
        .iter()
        .filter(|(chunk, _)| !reassembled.contains(chunk))
        .map(|(_, range)| range.clone())
        .collect();
    held.sort_unstable_by_key(|range| range.start);
    lone.retain(|record| {
        let offset = record.offset();
        // The ranges can overlap, and each is less than a chunk long: any that starts less
        // than a chunk before the record may hold it.
        let before = held.partition_point(|range| range.start <= offset);
        !held[..before]
            .iter()
            .rev()
            .take_while(|range| range.start + EVTX_CHUNK_SIZE as u64 > offset)
            .any(|range| range.contains(&offset))
    });
    lone
}

/// The bytes of a carved chunk as [`Found`] holds it: 64 KiB, zeros past what it holds.
fn carved_chunk<R: Read + Seek>(
    source: &mut R,
    offset: u64,
    carved: Carved,
    input: &mut Vec<u8>,
) -> Vec<u8> {
    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
    match carved.source {
        Source::Raw => {
            let _ = read_or_zero(source, offset, &mut chunk[..carved.held]);
        }
        Source::Lznt1(layout) => {
            let fragmented = Fragmented {
                extents: vec![offset..offset + layout.read_len as u64],
                layout: Some(layout),
            };
            fragmented.chunk(source, carved.held, input, &mut chunk);
        }
        // Not cut: it is not looked at again.
        Source::Fragments(_) => {}
    }
    chunk
}

/// `ranges` in order, with those that overlap or touch made one.
fn merge(mut ranges: Vec<RangeInclusive<u64>>) -> Vec<RangeInclusive<u64>> {
    ranges.sort_unstable_by_key(|range| *range.start());
    let mut merged: Vec<RangeInclusive<u64>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if *range.start() <= last.end().saturating_add(1) => {
                *last = *last.start()..=*last.end().max(range.end());
            }
            _ => merged.push(range),
        }
    }
    merged
}

/// Whether `id` is in one of `ranges`, which are in order and apart.
fn in_ranges(ranges: &[RangeInclusive<u64>], id: u64) -> bool {
    let after = ranges.partition_point(|range| *range.end() < id);
    ranges.get(after).is_some_and(|range| range.contains(&id))
}

/// Decodes the unit at each of `starts` (in order), a sub-block at a time up to the first that
/// holds a record's magic, and keeps the records in that one whose record IDs are in `wanted`,
/// by record ID, with where they are in the unit.
fn index_units<R: Read + Seek>(
    search: &mut Search<'_, R>,
    starts: &[u64],
    wanted: &[RangeInclusive<u64>],
) -> HashMap<u64, Vec<UnitRecord>> {
    /// How much of the source is read at once, at most.
    const WINDOW: usize = 1 << 20;
    /// How many bytes a unit takes, at most: 16 clusters of 4 KiB.
    const UNIT_MAX: usize = CLUSTERS_PER_UNIT * 4096;
    let mut index: HashMap<u64, Vec<UnitRecord>> = HashMap::new();
    let mut kept = 0usize;
    let mut window = Vec::new();
    let mut window_start = 0u64;
    let mut out = [0u8; SUB_BLOCK_SIZE];
    let finder = memchr::memmem::Finder::new(EVTX_RECORD_MAGIC);
    'units: for (n, &start) in starts.iter().enumerate() {
        let window_end = window_start + window.len() as u64;
        if start < window_start || start + UNIT_MAX as u64 > window_end {
            // Up to the end of the last unit that fits in a window, so that units far apart
            // are read alone.
            let len = starts[n..]
                .iter()
                .take_while(|&&next| {
                    next >= start && next - start + UNIT_MAX as u64 <= WINDOW as u64
                })
                .last()
                .map_or(UNIT_MAX, |&last| (last - start) as usize + UNIT_MAX);
            window = search.read(start, len);
            window_start = start;
        }
        let mut input = &window[(start - window_start) as usize..];
        for sub_block in 0..CLUSTERS_PER_UNIT {
            if *search.budget < SUB_BLOCK_SIZE as u64 || kept >= MAX_INDEXED {
                log::warn!(
                    "carving: the places where a cut chunk could go on are looked at up to \
                     offset {start}: the source has had its share of decoding"
                );
                break 'units;
            }
            let Ok(taken) = lznt1::decode_sub_block(input, &mut out) else {
                continue 'units;
            };
            *search.budget -= SUB_BLOCK_SIZE as u64;
            input = &input[taken..];
            let mut any = false;
            for at in finder.find_iter(&out) {
                let Some(id) = bytes::read_u64_le(&out, at + 8) else {
                    continue;
                };
                any = true;
                if in_ranges(wanted, id) && kept < MAX_INDEXED {
                    index.entry(id).or_default().push(UnitRecord {
                        unit: start,
                        offset: sub_block * SUB_BLOCK_SIZE + at,
                    });
                    kept += 1;
                }
            }
            if any {
                break;
            }
        }
    }
    index
}

/// Where the records that follow a break must be: the record ID of a record, and where it is
/// in the chunk. When the record at the break has a size, the next one is where it ends; the
/// record at the break itself may also start right at the break.
fn keys(chain: &Chain, header: &EvtxChunkHeader) -> Vec<(u64, usize)> {
    let mut keys = Vec::with_capacity(2);
    if let Some(size) = chain.cut_size
        && chain.next_id < header.last_event_record_id
    {
        keys.push((chain.next_id + 1, chain.end + size));
    }
    if chain.next_id <= header.last_event_record_id {
        keys.push((chain.next_id, chain.end));
    }
    keys
}

/// Puts together the cut chunk stored as it is at `offset`, whose bytes are `chunk`, from the
/// pieces of the source that the lone records point at.
fn put_raw<R: Read + Seek>(
    search: &mut Search<'_, R>,
    offset: u64,
    chunk: &[u8],
    header: &EvtxChunkHeader,
) -> Option<Fragmented> {
    // Each piece: where it starts in the chunk and in the source.
    let pieces = vec![(0usize, offset)];
    let fso = header.free_space_offset as usize;
    let pieces = raw_search(search, header, pieces, chunk.to_vec(), 1)?;
    let mut extents = Vec::with_capacity(pieces.len());
    for (n, &(at, from)) in pieces.iter().enumerate() {
        let end = pieces.get(n + 1).map_or(fso, |next| next.0);
        extents.push(from..from + (end - at) as u64);
    }
    Some(Fragmented {
        extents,
        layout: None,
    })
}

/// The chunk `pieces` make, up to its free space, read from the source.
fn raw_chunk<R: Read + Seek>(
    search: &mut Search<'_, R>,
    pieces: &[(usize, u64)],
    fso: usize,
) -> Vec<u8> {
    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
    for (n, &(at, from)) in pieces.iter().enumerate() {
        let end = pieces.get(n + 1).map_or(fso, |next| next.0);
        let bytes = search.read(from, end - at);
        chunk[at..at + bytes.len()].copy_from_slice(&bytes);
    }
    chunk
}

/// Looks for the piece that goes on with the chunk that `pieces` make so far, whose bytes are
/// `chunk`, and the pieces after it: depth first, up to [`MAX_FRAGMENTS`]. Gives the pieces of
/// the chunk once it is proven.
fn raw_search<R: Read + Seek>(
    search: &mut Search<'_, R>,
    header: &EvtxChunkHeader,
    pieces: Vec<(usize, u64)>,
    chunk: Vec<u8>,
    depth: usize,
) -> Option<Vec<(usize, u64)>> {
    let fso = header.free_space_offset as usize;
    let chain = chain(&chunk, header);
    let &(last_at, last_from) = pieces.last()?;
    // Where the sectors are, in the source: the chunk starts at one.
    let grid = pieces[0].1 % SECTOR as u64;
    // A place in the source that the next piece holds, where it is in the chunk, and the first
    // and last place in the chunk where the piece can start.
    let mut starts: Vec<(u64, usize, usize, usize)> = Vec::new();
    let after_last = (last_at + 1).next_multiple_of(SECTOR);
    for (id, record_at) in keys(&chain, header) {
        if record_at >= fso || record_at < chain.end {
            continue;
        }
        // The break is at a sector, past the records that follow each other, or at the record
        // when the piece starts with it.
        let first = if record_at == chain.end {
            chain.end
        } else {
            chain.end.next_multiple_of(SECTOR)
        };
        let places = search.lone.get(&id).cloned().unwrap_or_default();
        for place in places.into_iter().take(MAX_PLACES) {
            starts.push((place, record_at, first.max(after_last), record_at));
        }
    }
    // The next chunk of the log, when the last piece goes on up to it: the break is in the
    // record that follows the last one whole, or in its header.
    let next_chunks = search
        .next_chunks
        .get(&header.last_event_record_id.wrapping_add(1))
        .cloned()
        .unwrap_or_default();
    let last = (chain.end + chain.cut_size.unwrap_or(0))
        .max(chain.end + EVTX_RECORD_HEADER_SIZE)
        .min(fso - 1);
    for (next_chunk, compressed) in next_chunks.into_iter().take(MAX_PLACES) {
        if !compressed {
            let first = chain.end.next_multiple_of(SECTOR).max(after_last);
            starts.push((next_chunk, EVTX_CHUNK_SIZE, first, last));
        }
    }
    let mut next = Vec::new();
    for (place, place_at, first, last) in starts {
        if place.wrapping_sub(place_at as u64) % SECTOR as u64 != grid {
            continue;
        }
        for at in (first..=last).filter(|at| at % SECTOR == 0) {
            let Some(from) = place.checked_sub((place_at - at) as u64) else {
                continue;
            };
            // Not the bytes it already has from the last piece.
            if from == last_from + (at - last_at) as u64 {
                continue;
            }
            if from >= search.source_len {
                continue;
            }
            if !search.spend(fso) {
                return None;
            }
            let mut joined = pieces.clone();
            joined.push((at, from));
            let bytes = raw_chunk(search, &joined, fso);
            if proven(&bytes, header) {
                return Some(joined);
            }
            // The records go on past the one that the break cut: there may be another break.
            if self::chain(&bytes, header).end > chain.end.max(at) {
                next.push((joined, bytes));
            }
        }
    }
    if depth + 1 >= MAX_FRAGMENTS {
        return None;
    }
    for (joined, bytes) in next {
        if let Some(found) = raw_search(search, header, joined, bytes, depth + 1) {
            return Some(found);
        }
    }
    None
}

/// A compressed chunk being put together: its LZNT1 data so far, from the pieces of the source.
#[derive(Clone)]
struct Joined {
    /// Each piece: where it starts in `input` and in the source.
    pieces: Vec<(usize, u64)>,
    /// The bytes of the pieces, one after the other, as many as decoding a chunk looks at.
    input: Vec<u8>,
}

impl Joined {
    /// The pieces up to `at` in the input, then the source from `from`.
    fn splice<R: Read + Seek>(&self, search: &mut Search<'_, R>, at: usize, from: u64) -> Joined {
        let mut pieces: Vec<(usize, u64)> = self
            .pieces
            .iter()
            .copied()
            .filter(|&(start, _)| start < at)
            .collect();
        pieces.push((at, from));
        let mut input = self.input[..at.min(self.input.len())].to_vec();
        input.extend_from_slice(&search.read(from, compressed::MAX_INPUT_LEN.saturating_sub(at)));
        Joined { pieces, input }
    }
}

/// Decodes `joined`, whose first byte is at `offset` in the source, with `units` into `chunk`.
fn decode<R: Read + Seek>(
    search: &mut Search<'_, R>,
    joined: &Joined,
    offset: u64,
    units: Units,
    chunk: &mut [u8],
) -> Option<lznt1::Decoded> {
    if !search.spend(EVTX_CHUNK_SIZE) {
        return None;
    }
    let mut layout = Layout::new(Some(units), EVTX_CHUNK_SIZE);
    let decoded = layout.decode(&joined.input, offset, &mut Prefix::default(), chunk);
    Some(decoded)
}

/// A way of going on with a compressed chunk that holds up past a break.
struct Lead {
    joined: Joined,
    units: Units,
    /// How far its records follow each other.
    chain_end: usize,
}

/// Where a unit that goes on with a cut compressed chunk is in the chunk.
#[derive(Debug, Clone, Copy)]
enum Anchor {
    /// The unit after the one that the break is in.
    AfterBreak,
    /// The unit that holds the chunk's last 4 KiB, which the next chunk of the log starts in.
    Last,
}

/// A cut compressed chunk at one of its breaks: what goes on with it is looked for.
struct Break<'h> {
    /// Where its LZNT1 data starts in the source.
    offset: u64,
    header: &'h EvtxChunkHeader,
    /// Its LZNT1 data up to the break and past it, from where it was.
    joined: Joined,
    /// How its units follow each other, when that is known.
    units: Option<Units>,
    /// How far its records follow each other up to the break.
    chain: Chain,
    chunk: Vec<u8>,
    /// The best way of going on so far, when none is proven.
    lead: Option<Lead>,
    /// The way of going on that proves the chunk.
    proven: Option<(Joined, Units)>,
}

impl Break<'_> {
    /// Weighs the chunk that `joined` makes, decoded with `units`: proven, or a lead when its
    /// records follow each other past `past`, further than the best lead so far. True when it
    /// is proven, or nothing more can be tried.
    fn weigh<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        joined: Joined,
        units: Units,
        past: usize,
    ) -> bool {
        if decode(search, &joined, self.offset, units, &mut self.chunk).is_none() {
            return true;
        }
        if proven(&self.chunk, self.header) {
            self.proven = Some((joined, units));
            return true;
        }
        let chain_end = chain(&self.chunk, self.header).end;
        if chain_end > past
            && self
                .lead
                .as_ref()
                .is_none_or(|lead| chain_end > lead.chain_end)
        {
            self.lead = Some(Lead {
                joined,
                units,
                chain_end,
            });
        }
        false
    }

    /// Looks for a unit that goes on with the chunk after a break between units: one that holds
    /// the record after the break where the chunk's next unit would hold it.
    fn between_units<R: Read + Seek>(&mut self, search: &mut Search<'_, R>) {
        for (id, record_at) in keys(&self.chain, self.header) {
            let places = search.units.get(&id).cloned().unwrap_or_default();
            for place in places.into_iter().take(MAX_PLACES) {
                // Where the unit would start in the chunk.
                let Some(unit_at) = record_at.checked_sub(place.offset) else {
                    continue;
                };
                if unit_at < self.chain.end.max(SUB_BLOCK_SIZE) || unit_at >= EVTX_CHUNK_SIZE {
                    continue;
                }
                for way in ways(self.units, place.unit) {
                    let size = way.clusters.unit_size();
                    if (unit_at + compressed::CHUNK_IN_UNIT) % size != 0 {
                        continue;
                    }
                    // Where that unit starts in the data as it is, which goes on elsewhere there.
                    let Some(decoded) =
                        decode(search, &self.joined, self.offset, way, &mut self.chunk)
                    else {
                        return;
                    };
                    let Some(&(at, _)) = decoded
                        .unit_starts()
                        .iter()
                        .find(|&&(_, out)| out == unit_at)
                    else {
                        continue;
                    };
                    let spliced = self.joined.splice(search, at, place.unit);
                    if self.weigh(search, spliced, way, record_at) {
                        return;
                    }
                }
            }
        }
    }

    /// Looks for the rest of the chunk up to the unit that starts at `anchor` in the source,
    /// which is `which` of the chunk's units. The break is in the unit that holds the end of
    /// the records that follow each other, at a cluster boundary, and the data after it is in
    /// the clusters before the anchor: the sub-blocks of the units from the break on must end
    /// where the anchor starts.
    fn anchored<R: Read + Seek>(&mut self, search: &mut Search<'_, R>, anchor: u64, which: Anchor) {
        for way in ways(self.units, anchor) {
            let size = way.clusters.unit_size();
            // The break is in the unit where the record cut by it starts, or in one that the
            // rest of that record would be in.
            let unit_of = |at: usize| (at + compressed::CHUNK_IN_UNIT) / size;
            let first = unit_of(self.chain.end);
            let last = unit_of(self.chain.end + self.chain.cut_size.unwrap_or(1) - 1);
            let mut decoded = None;
            for broken in first..=last {
                let anchor_unit = match which {
                    Anchor::AfterBreak => broken + 1,
                    Anchor::Last => EVTX_CHUNK_SIZE / size,
                };
                if anchor_unit <= broken || anchor_unit * size > EVTX_CHUNK_SIZE {
                    continue;
                }
                if decoded.is_none() {
                    let Some(this) =
                        decode(search, &self.joined, self.offset, way, &mut self.chunk)
                    else {
                        return;
                    };
                    decoded = Some(this);
                }
                let Some(&(unit_in, _)) = decoded
                    .as_ref()
                    .and_then(|decoded| decoded.unit_starts().get(broken))
                else {
                    continue;
                };
                if self.across(search, way, anchor, broken, anchor_unit, unit_in) {
                    return;
                }
            }
        }
    }

    /// Tries each break at a cluster boundary in unit `broken`, which starts at `unit_in` in
    /// the data, with the data after it in the clusters right before `anchor`, which is where
    /// unit `anchor_unit` starts. True when nothing more can be tried.
    fn across<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        way: Units,
        anchor: u64,
        broken: usize,
        anchor_unit: usize,
        unit_in: usize,
    ) -> bool {
        let cluster = way.clusters.size as usize;
        let size = way.clusters.unit_size();
        // The clusters before the anchor that the units from the break on can take.
        let most = (anchor_unit - broken) * size;
        let window_start = anchor.saturating_sub(most as u64);
        let window = search.read(window_start, (anchor - window_start) as usize + 2);
        let joined = self.joined.clone();
        let walk = Walk {
            joined: &joined,
            offset: self.offset,
            units: way,
            unit_in,
            units_from: broken,
            units_to: anchor_unit,
            window: &window,
            window_start,
        };
        let first_break = way.clusters.next_boundary(self.offset + unit_in as u64 + 1);
        let breaks = (first_break - self.offset..)
            .step_by(cluster)
            .map(|at| at as usize)
            .take_while(|&at| at <= unit_in + size && at <= joined.input.len());
        for at_break in breaks {
            for clusters in 1..=most / cluster {
                let Some(from) = anchor.checked_sub((clusters * cluster) as u64) else {
                    break;
                };
                if from < window_start || !search.charge(64) {
                    break;
                }
                if walk.end(at_break, from) != Some(at_break + clusters * cluster) {
                    continue;
                }
                let spliced = joined.splice(search, at_break, from);
                if self.weigh(search, spliced, way, self.chain.end) {
                    return true;
                }
            }
        }
        false
    }
}

/// The sub-blocks of a compressed chunk's units from one on, walked by their headers as
/// [`lznt1::decode_units`] walks them, with the data going on elsewhere from a break.
struct Walk<'w> {
    joined: &'w Joined,
    offset: u64,
    units: Units,
    /// Where the first unit walked starts in the data, and its number in the chunk.
    unit_in: usize,
    units_from: usize,
    /// The number of the unit where the walk ends.
    units_to: usize,
    /// The source from `window_start`, which holds the data after the break.
    window: &'w [u8],
    window_start: u64,
}

impl Walk<'_> {
    /// Where unit `units_to` starts in the data, when it goes on from `from` in the source at
    /// `at_break`.
    fn end(&self, at_break: usize, from: u64) -> Option<usize> {
        let byte = |at: usize| {
            if at < at_break {
                return self.joined.input.get(at).copied();
            }
            let position = (from + (at - at_break) as u64).checked_sub(self.window_start)?;
            self.window.get(position as usize).copied()
        };
        let header = |at: usize| Some(u16::from_le_bytes([byte(at)?, byte(at + 1)?]));
        let clusters = self.units.clusters;
        let size = clusters.unit_size();
        let mut at = self.unit_in;
        for unit in self.units_from..self.units_to {
            let unit_start = at;
            let sub_blocks = if unit == 0 {
                first_unit_len(clusters.size) / SUB_BLOCK_SIZE
            } else {
                size / SUB_BLOCK_SIZE
            };
            let mut stored = false;
            for _ in 0..sub_blocks {
                let value = header(at)?;
                if value == 0 {
                    break;
                }
                match lznt1::parse_header(value) {
                    Some((_, len)) => at += 2 + len,
                    // A unit after the first whose headers do not hold up is stored as it is.
                    None if unit > 0 => {
                        stored = true;
                        break;
                    }
                    None => return None,
                }
            }
            // So is one that takes more than 15 clusters.
            if unit > 0 && (stored || at - unit_start > size - clusters.size as usize) {
                at = unit_start + size;
                continue;
            }
            if header(at) == Some(0) {
                let position = self.offset + at as u64;
                let on_boundary = clusters.next_boundary(position) == position;
                if !on_boundary || self.units.marker_on_boundary {
                    at += 2;
                }
            }
            at = (clusters.next_boundary(self.offset + at as u64) - self.offset) as usize;
        }
        Some(at)
    }
}

/// Where the compression unit that the compressed chunk whose data starts at `next_chunk`
/// starts in may start: a sector whose sub-block ends where that chunk's data starts.
fn unit_before<R: Read + Seek>(search: &mut Search<'_, R>, next_chunk: u64) -> Vec<u64> {
    let start = next_chunk.saturating_sub(lznt1::MAX_SUB_BLOCK_LEN as u64);
    let window = search.read(start, (next_chunk - start) as usize);
    (start.next_multiple_of(SECTOR as u64)..next_chunk)
        .step_by(SECTOR)
        .filter(|&at| {
            lznt1::sub_block_len(&window[(at - start) as usize..])
                .is_some_and(|len| at + len as u64 == next_chunk)
        })
        .collect()
}

/// Puts together the cut compressed chunk whose LZNT1 data starts at `offset` and that decodes
/// as `layout` up to the break.
fn put_compressed<R: Read + Seek>(
    search: &mut Search<'_, R>,
    offset: u64,
    layout: Layout,
    header: &EvtxChunkHeader,
) -> Option<Fragmented> {
    let mut joined = Joined {
        pieces: vec![(0, offset)],
        input: search.read(offset, compressed::MAX_INPUT_LEN),
    };
    let mut units = layout.units;
    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
    // The scan takes the cluster size that decodes the most bytes of whole records. When the
    // records that follow each other end in the first unit, a unit from elsewhere can decode
    // whole records with another cluster size, at other places in the chunk: then the cluster
    // size is not known.
    if let Some(known) = units {
        decode(search, &joined, offset, known, &mut chunk)?;
        if chain(&chunk, header).end <= first_unit_len(known.clusters.size) {
            units = None;
        }
    }
    // The units that the next chunk of the log starts in.
    let next_chunks: Vec<u64> = search
        .next_chunks
        .get(&header.last_event_record_id.wrapping_add(1))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|&(_, compressed)| compressed)
        .take(MAX_PLACES)
        .flat_map(|(next_chunk, _)| unit_before(search, next_chunk))
        .collect();
    for _ in 1..MAX_FRAGMENTS {
        // With the cluster size not known, the chunk's records end in its first unit with any:
        // decoded as with 4 KiB clusters, its first unit is all there is.
        let assumed = units.unwrap_or(Units {
            clusters: Clusters {
                size: 4096,
                phase: 0,
            },
            marker_on_boundary: true,
        });
        decode(search, &joined, offset, assumed, &mut chunk)?;
        let mut at_break = Break {
            offset,
            header,
            chain: chain(&chunk, header),
            joined,
            units,
            chunk,
            lead: None,
            proven: None,
        };
        at_break.between_units(search);
        // A unit that goes on with the records after a break between units can also come after
        // a break inside a unit, with the end of the broken unit wrong: its lead does not keep
        // the search for the data after a break inside the unit from running.
        let leads = |at_break: &Break<'_>| at_break.lead.as_ref().map(|lead| lead.chain_end);
        let between = leads(&at_break);
        if at_break.proven.is_none() {
            for anchor in units_after_break(search, &at_break.chain, header) {
                at_break.anchored(search, anchor, Anchor::AfterBreak);
                if at_break.proven.is_some() || leads(&at_break) != between {
                    break;
                }
            }
        }
        let after_break = leads(&at_break);
        if at_break.proven.is_none() {
            for &anchor in &next_chunks {
                at_break.anchored(search, anchor, Anchor::Last);
                if at_break.proven.is_some() || leads(&at_break) != after_break {
                    break;
                }
            }
        }
        if let Some((joined, units)) = at_break.proven {
            return Some(finish(offset, header, &joined, units));
        }
        let lead = at_break.lead?;
        joined = lead.joined;
        units = Some(lead.units);
        chunk = at_break.chunk;
    }
    None
}

/// The units that hold a record past the record that a break cut, in order of where they are.
fn units_after_break<R: Read + Seek>(
    search: &Search<'_, R>,
    chain: &Chain,
    header: &EvtxChunkHeader,
) -> Vec<u64> {
    let last_id = header
        .last_event_record_id
        .min(chain.next_id.saturating_add(IDS_AFTER_BREAK));
    let mut places = Vec::new();
    for id in chain.next_id.saturating_add(1)..=last_id {
        if let Some(found) = search.units.get(&id) {
            places.extend(found.iter().map(|place| place.unit));
        }
        if places.len() >= MAX_PLACES {
            break;
        }
    }
    places.sort_unstable();
    places.dedup();
    places
}

/// The pieces of a compressed chunk that `joined` and `units` prove: as many as its decode up to
/// the end of the unit that holds its free space looks at.
fn finish(offset: u64, header: &EvtxChunkHeader, joined: &Joined, units: Units) -> Fragmented {
    let fso = header.free_space_offset as usize;
    let mut layout = Layout::new(Some(units), unit_end(units.clusters, fso));
    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
    layout.decode(&joined.input, offset, &mut Prefix::default(), &mut chunk);
    let read_len = layout.read_len;
    let mut extents = Vec::with_capacity(joined.pieces.len());
    for (n, &(at, from)) in joined.pieces.iter().enumerate() {
        let end = joined
            .pieces
            .get(n + 1)
            .map_or(read_len, |next| next.0)
            .min(read_len);
        if end > at {
            extents.push(from..from + (end - at) as u64);
        }
    }
    Fragmented {
        extents,
        layout: Some(layout),
    }
}

/// The ways that the clusters can be, for a unit that starts at `unit` in the source: those of
/// `units` when they are known and the unit is at a cluster boundary of them, else each cluster
/// size with the phase that the unit gives, and each way of reading an end marker on a
/// boundary.
fn ways(units: Option<Units>, unit: u64) -> Vec<Units> {
    match units {
        Some(units) => {
            let clusters = units.clusters;
            (unit % u64::from(clusters.size) == u64::from(clusters.phase))
                .then_some(units)
                .into_iter()
                .collect()
        }
        None => lznt1::CLUSTER_SIZES
            .iter()
            .flat_map(|&size| {
                let clusters = Clusters {
                    size,
                    phase: (unit % u64::from(size)) as u32,
                };
                [true, false].map(|marker_on_boundary| Units {
                    clusters,
                    marker_on_boundary,
                })
            })
            .collect(),
    }
}
