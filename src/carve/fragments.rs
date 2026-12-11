//! Chunks split across fragments of their file.
//!
//! A log on a volume is often fragmented: its clusters are in more than one run, so a chunk can
//! start in one place of the source and go on in another, at a cluster boundary. The scan carves
//! such a chunk up to the break: its records stop there. Such a chunk is a cut chunk: it is not
//! proven (see [`Verdict`]), and its records, which follow each other from the end of its header
//! with record IDs that count up by one, stop before its free space.
//!
//! The rest of a cut chunk is looked for once the scan is done, only for cut chunks. The record
//! that the break cuts in two says where the next record starts in the chunk, and that record's
//! ID is the next one: so the piece of the source that goes on with the chunk holds a record
//! with that ID at that place. At each break, each place that may go on with the chunk is tried,
//! and the one that proves the chunk is taken; when none does, the one whose records go on the
//! furthest past the break is, and the search goes on from its own break, up to 8 pieces.
//!
//! - In a chunk stored as it is, the next record is a lone record (see [`super::lone`]), at the
//!   place where the piece starts plus how far into it the record is. The piece starts at a
//!   512-byte sector of the chunk, after the record before the break. When the break cuts the
//!   chunk's last record, there is no next record: the next chunk of the log, the one whose
//!   first record ID is one more than this chunk's last, starts right after the chunk when the
//!   file goes on there, so the piece is looked for before it. That needs no lone records.
//! - In a chunk that NTFS compressed, a fragment ends between compression units or inside one.
//!   The places where a compressed unit could start (see [`compressed::unit_start`]), at a
//!   512-byte sector outside the chunks that are proven, are each decoded once, one 4 KiB
//!   sub-block after the other up to the first that holds a record, and the record IDs in that
//!   sub-block of the cut chunks are kept. A unit that holds the next record at the place that
//!   the cut chunk's next unit would hold it goes on with the chunk. When the break is inside a
//!   unit (the one where the cut record starts, or one that the rest of that record would be
//!   in), a unit after it is found the same way, by a record past the break, or else the unit
//!   where the next chunk of the log starts is taken. The end of the broken unit is then looked
//!   for in the clusters before that unit: the sub-blocks of the units from the break on must
//!   end where it starts.
//!
//! A chunk put together this way is kept only when it is proven: its events CRC32 matches the
//! bytes put together, or, if its flags say that it has no CRC32, its records follow each other
//! from its header to its free space, with each record ID one more than the one before, from the
//! first to the last that its header names. That second proof is weaker: two pieces can fit the
//! records' IDs, sizes and places alike with other values. So a chunk without a CRC32 is not put
//! together when two pieces at a break prove it with other bytes, and the pieces after its first
//! are not taken to be its own: the lone records in them are kept. Nothing else is taken for proof: a chunk whose events
//! CRC32 is wrong (stale, as in a log that was not closed) is not put together, as a piece that
//! fits its records but not its CRC32 could be another chunk's. A chunk put together is kept up
//! to its free space: its slack is not. A cut chunk that is a copy of a chunk that is proven,
//! found whole or put together, is dropped. A cut chunk that is not put together keeps its
//! records up to the break, as before.
//!
//! A lone record in the bytes that a chunk kept stored as it is owns is that chunk's, and is
//! dropped (see [`Found::without_owned`]); the others stay lone records. A chunk found whole, or
//! put together and proven by its CRC32, owns all of its pieces. A cut chunk owns its records up
//! to the break, though the bytes after it, which the source holds, are read as the rest of the
//! chunk. A chunk without a CRC32 put together by its records owns its first piece: the records
//! of the pieces after it come out twice, in the chunk and as lone records.
//!
//! Limits: a chunk stored as it is is put together from a lone record after each break, so
//! only with lone records on ([`super::Scan::LoneRecords`] or more) and when that record holds
//! up alone, or from the next chunk of the log when the break cuts its last record. A compressed chunk is put
//! together only when the units after the break hold LZNT1 data: a unit stored as it is holds
//! no index entry. A chunk is not put together when each break needs a piece of the source that
//! holds none of its records' starts and no next chunk follows it. The pieces must start at a
//! cluster boundary of the chunk: a 512-byte sector for a raw one, a cluster of the cluster size
//! of a compressed one.
//!
//! The search has a budget: the decoding that a source is allowed (see the
//! [module docs](super)), and a few dozen joins for each cut chunk, so its time grows with the
//! source. Each chunk is in at most 8 pieces.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::ops::{Range, RangeInclusive};

use super::compressed::{self, CHUNK_IN_UNIT, Layout, first_unit_len, unit_end};
use super::lone::FoundRecord;
use super::lznt1::{self, CLUSTERS_PER_UNIT, Decoded, Prefix, SUB_BLOCK_SIZE, UnitKind, Units};
use super::stored::Stored;
use super::{Found, SCAN_BLOCK_SIZE, SECTOR, find_unit_starts, read_or_zero};
use crate::evtx_chunk::{Chain, EvtxChunkHeader, verdict};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC};
use crate::utils::bytes;

/// How many pieces of the source a chunk is put together from, at most.
const MAX_FRAGMENTS: usize = 8;
/// How many ways of putting a cut chunk together are decoded or checked, at most.
const MAX_TRIES: usize = 64;
/// How many places that may go on with a cut chunk are tried for each record that shows where,
/// of those at a cluster boundary of the chunk: a crafted source can hold a record ID anywhere.
const MAX_PLACES: usize = 16;
/// How many records found in units are looked at, at most, for one way that a cut chunk could
/// go on: copies of a log can hold the same records many times, and a crafted source can hold
/// them without end.
const MAX_LOOKED: usize = 1024;
/// The size of the smallest compression unit: 16 clusters of 512 bytes. Every unit size is a
/// multiple of it.
const SMALLEST_UNIT: usize = CLUSTERS_PER_UNIT * 512;
/// How many records in the units that may go on with a cut chunk are kept, at most.
const MAX_INDEXED: usize = 1 << 20;
/// How many chunk starts are kept for finding the next chunk of a cut one, at most: 24 MiB.
pub(super) const MAX_CHUNK_STARTS: usize = 1 << 20;
/// How many places where a compression unit could start are kept, at most.
pub(super) const MAX_UNIT_STARTS: usize = 1 << 22;

/// What the scan notes for putting cut chunks together.
#[derive(Debug, Default)]
pub(super) struct AfterScan {
    /// How much decoding the source is still allowed.
    pub(super) budget: u64,
    /// The places, in order, where a compressed unit could start, from `units_noted_from` on.
    pub(super) unit_starts: Vec<u64>,
    /// Where the first compressed chunk found could start: no place is noted before it, and
    /// those before it are looked for only if a compressed chunk is cut.
    pub(super) units_noted_from: Option<u64>,
    /// Where each chunk found starts, copies too: the next chunk of a log shows where the last
    /// piece of a cut chunk ends, and each copy of a log can be fragmented elsewhere.
    pub(super) chunk_starts: Vec<ChunkStart>,
    /// Whether `chunk_starts` reached [`MAX_CHUNK_STARTS`].
    chunk_starts_full: bool,
}

impl AfterScan {
    /// Notes where a chunk found starts, up to [`MAX_CHUNK_STARTS`]: past that, a cut chunk
    /// is not looked for before the chunks found later.
    pub(super) fn note_chunk_start(&mut self, start: ChunkStart) {
        if self.chunk_starts.len() < MAX_CHUNK_STARTS {
            self.chunk_starts.push(start);
        } else if !self.chunk_starts_full {
            self.chunk_starts_full = true;
            log::warn!(
                "carving: too many chunks found; those from offset {} on are not looked at as \
                 the next chunk of a cut one",
                start.offset
            );
        }
    }
}

/// Where a chunk found starts, and its first record ID.
#[derive(Debug, Clone, Copy)]
pub(super) struct ChunkStart {
    pub(super) first_id: u64,
    pub(super) offset: u64,
    pub(super) compressed: bool,
}

/// What [`reassemble`] did.
#[derive(Debug, Default)]
pub(super) struct Outcome {
    /// How many cut chunks were put together.
    pub(super) joined: usize,
    /// How many cut chunks were dropped: copies of a chunk found whole or put together.
    pub(super) copies: usize,
    /// How many records and chunks found elsewhere in the source were looked at as ways of
    /// going on with a cut chunk: the work of the search, which a crafted source must not make
    /// grow faster than the source.
    pub(super) looked: u64,
}

/// Stores the chunk of entry `index` of `found` as `stored`, of which its free space is held,
/// when its bytes there prove it (see [`Verdict`](crate::evtx_chunk::Verdict)): in the place of
/// the entry, or dropped with it when it is a copy of a chunk kept (see [`Found::store`]). Gives
/// where the chunk is kept, when it was proven. A read error is not a proof.
pub(super) fn install<R: Read + Seek>(
    found: &mut Found,
    source: &mut R,
    index: usize,
    stored: Stored,
    header: &EvtxChunkHeader,
) -> Option<usize> {
    let held = header.free_space_offset as usize;
    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
    if let Err(error) =
        stored.materialize(source, held, EVTX_CHUNK_SIZE, &mut Vec::new(), &mut chunk)
    {
        log::warn!(
            "carving: the pieces of the chunk at offset {} could not be read: {error}",
            stored.offset()
        );
        return None;
    }
    let verdict = verdict(&chunk, header);
    if !verdict.proven {
        return None;
    }
    log::info!(
        "carving: the chunk at offset {} is put together from {} pieces of the source: {:?}",
        stored.offset(),
        stored.extents().len(),
        stored.extents()
    );
    let entry = found.entry(stored, held, &chunk, header, &verdict);
    Some(found.store(entry, Some(index)))
}

/// Puts together the cut chunks of `found`, where the source proves how (see the
/// [module docs](self)), and drops the cut chunks that are copies of a proven one. `lone` are
/// the lone records found.
pub(super) fn reassemble<R: Read + Seek>(
    source: &mut R,
    source_len: u64,
    found: &mut Found,
    after: AfterScan,
    lone: &[FoundRecord],
) -> Outcome {
    let mut outcome = Outcome::default();
    let cut: Vec<usize> = (0..found.entries.len())
        .filter(|&n| is_cut(found, n))
        .collect();
    if cut.is_empty() {
        return outcome;
    }
    // The record IDs that the cut chunks want, raw and compressed, and those of the chunks
    // that come after them in their logs.
    let mut wanted: [Vec<RangeInclusive<u64>>; 2] = [Vec::new(), Vec::new()];
    let mut after_cut = HashSet::new();
    for &n in &cut {
        let entry = &found.entries[n];
        if let Some(ids) = entry.header.record_id_range() {
            after_cut.insert(ids.end().wrapping_add(1));
            wanted[usize::from(entry.carved.stored.layout().is_some())].push(ids);
        }
    }
    let [raw_ids, compressed_ids] = wanted.map(merge);
    let mut search = Search {
        source,
        source_len,
        budget: after.budget,
        tries: 0,
        copies_looked: 0,
        units: Index::default(),
        lone: Index::new(
            lone.iter()
                .filter(|record| in_ranges(&raw_ids, record.event_record_id()))
                .map(|record| {
                    let key = (record.event_record_id(), sector_phase(record.offset()));
                    (key, record.offset())
                })
                .collect(),
        ),
        next_chunks: Index::new(
            after
                .chunk_starts
                .iter()
                .filter(|start| after_cut.contains(&start.first_id))
                .map(|start| {
                    let phase = if start.compressed {
                        0
                    } else {
                        sector_phase(start.offset)
                    };
                    ((start.first_id, start.compressed, phase), start.offset)
                })
                .collect(),
        ),
        scratch: Scratch::default(),
    };
    if !compressed_ids.is_empty() {
        let mut starts = match after.units_noted_from {
            Some(from) => unit_starts_before(&mut search, found, from),
            None => Vec::new(),
        };
        starts.extend(after.unit_starts);
        search.units = index_units(&mut search, &starts, &compressed_ids);
    }

    // The proven chunks, by the CRC32 of their header.
    let mut proven: HashMap<u32, Vec<usize>> = HashMap::new();
    for (n, entry) in found.entries.iter().enumerate() {
        if !entry.dropped && entry.verdict.proven {
            proven.entry(entry.head_crc).or_default().push(n);
        }
    }
    for &index in &cut {
        if found.entries[index].dropped {
            continue;
        }
        // A copy of a chunk found whole adds nothing: its records up to the cut are that
        // chunk's.
        if copy_of_proven(
            found,
            &proven,
            search.source,
            &mut search.copies_looked,
            index,
        ) {
            found.remove(index);
            outcome.copies += 1;
            continue;
        }
        let entry = &found.entries[index];
        let header = entry.header.clone();
        let Some(stored) = put_together(
            &mut search,
            entry.carved.stored.offset(),
            entry.carved.stored.layout(),
            &header,
            entry.verdict.chain,
        ) else {
            continue;
        };
        if let Some(kept) = install(found, search.source, index, stored, &header) {
            if found.entries[index].dropped {
                outcome.copies += 1;
            } else {
                outcome.joined += 1;
            }
            let twins = proven.entry(found.entries[kept].head_crc).or_default();
            if !twins.contains(&kept) {
                twins.push(kept);
            }
        }
    }
    // The cut chunks before a copy of theirs that was put together.
    for &index in &cut {
        if is_cut(found, index)
            && copy_of_proven(
                found,
                &proven,
                search.source,
                &mut search.copies_looked,
                index,
            )
        {
            found.remove(index);
            outcome.copies += 1;
        }
    }
    outcome.looked = search.units.looked.get()
        + search.lone.looked.get()
        + search.next_chunks.looked.get()
        + search.copies_looked;
    outcome
}

/// Whether entry `n` of `found` is kept, and cut.
fn is_cut(found: &Found, n: usize) -> bool {
    let entry = &found.entries[n];
    !entry.dropped && entry.verdict.is_cut(&entry.header)
}

/// Whether the cut chunk of entry `index` of `found` is a copy of a proven chunk kept: one with
/// the same header whose bytes up to where the cut one's records stop are the same. `proven`
/// are the entries that are proven, by the CRC32 of their header; up to [`MAX_PLACES`] of them
/// are compared, as a crafted source can hold any number of chunks with one header.
fn copy_of_proven<R: Read + Seek>(
    found: &Found,
    proven: &HashMap<u32, Vec<usize>>,
    source: &mut R,
    looked: &mut u64,
    index: usize,
) -> bool {
    let entry = &found.entries[index];
    let end = entry.verdict.chain.end;
    let candidates = proven.get(&entry.head_crc).map_or(&[][..], Vec::as_slice);
    let mut twins = candidates
        .iter()
        .map(|&n| (n, &found.entries[n]))
        .inspect(|_| *looked += 1)
        .filter(|&(n, twin)| n != index && !twin.dropped && twin.verdict.proven)
        .take(MAX_PLACES);
    let Some(first) = twins.next() else {
        return false;
    };
    let mut input = Vec::new();
    let mut read = |carved: &super::Carved| {
        let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
        carved
            .stored
            .materialize(source, carved.held, end, &mut input, &mut chunk)
            .ok()
            .map(|()| chunk)
    };
    let Some(cut) = read(&entry.carved) else {
        return false;
    };
    std::iter::once(first)
        .chain(twins)
        .any(|(_, twin)| read(&twin.carved).is_some_and(|chunk| chunk[..end] == cut[..end]))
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

/// Things found in the source, by a key that starts with a record ID, each key in the order
/// found.
struct Index<K, T> {
    entries: Vec<(K, T)>,
    /// How many of them were looked at.
    looked: Cell<u64>,
}

impl<K, T> Default for Index<K, T> {
    fn default() -> Self {
        Index {
            entries: Vec::new(),
            looked: Cell::new(0),
        }
    }
}

impl<K: Ord + Copy, T> Index<K, T> {
    fn new(mut entries: Vec<(K, T)>) -> Self {
        entries.sort_by_key(|&(key, _)| key);
        Index {
            entries,
            looked: Cell::new(0),
        }
    }

    /// Those with a key in `keys`, by key.
    fn range(&self, keys: RangeInclusive<K>) -> impl Iterator<Item = &T> {
        let from = self
            .entries
            .partition_point(|&(key, _)| key < *keys.start());
        let to = self.entries.partition_point(|&(key, _)| key <= *keys.end());
        self.entries[from..to.max(from)].iter().map(|(_, found)| {
            self.looked.set(self.looked.get() + 1);
            found
        })
    }

    fn get(&self, key: K) -> impl Iterator<Item = &T> {
        self.range(key..=key)
    }
}

/// Where `offset` is in its 512-byte sector.
fn sector_phase(offset: u64) -> u16 {
    (offset % SECTOR as u64) as u16
}

/// What putting cut chunks together uses.
struct Search<'s, R> {
    source: &'s mut R,
    source_len: u64,
    /// How much more may be decoded and read.
    budget: u64,
    /// How many joins are left for the chunk being put together.
    tries: usize,
    /// The records of the cut compressed chunks in units that may go on with them, in the first
    /// sub-block of each unit that holds a record's magic: where the unit starts in the source,
    /// by record ID and where the record starts in what the unit decodes to, so that those at
    /// the place of a unit of a chunk are found without looking at the others.
    units: Index<(u64, u32), u64>,
    /// The lone records of the cut raw chunks: where they are in the source, by record ID and
    /// where they are in their sector, so that those at a sector of a chunk are found without
    /// looking at the others.
    lone: Index<(u64, u16), u64>,
    /// The chunks that may come after the cut chunks in their log: where they start in the
    /// source, by first record ID, whether they are compressed, and, for a raw one, where it
    /// starts in its sector.
    next_chunks: Index<(u64, bool, u16), u64>,
    /// How many chunks kept were looked at as ones that a cut chunk could be a copy of.
    copies_looked: u64,
    /// The buffers of the chunk being put together, kept for the next.
    scratch: Scratch,
}

/// The buffers of a [`Break`].
#[derive(Default)]
struct Scratch {
    joined: Joined,
    trial: Joined,
    chunk: Vec<u8>,
    window: Vec<u8>,
}

impl<R: Read + Seek> Search<'_, R> {
    /// Fills `buf` with the bytes of the source at `offset`: zeros past its end, and where they
    /// can't be read. Gives how many the source holds.
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> usize {
        let len = self.source_len.saturating_sub(offset).min(buf.len() as u64) as usize;
        let _ = read_or_zero(self.source, offset, &mut buf[..len]);
        buf[len..].fill(0);
        len
    }

    /// Takes `cost` from the budget. False when it is spent.
    fn charge(&mut self, cost: u64) -> bool {
        let Some(left) = self.budget.checked_sub(cost) else {
            return false;
        };
        self.budget = left;
        true
    }

    /// Takes a try, and `cost` from the budget. False when either is spent.
    fn spend(&mut self, cost: usize) -> bool {
        if self.tries == 0 || !self.charge(cost as u64) {
            return false;
        }
        self.tries -= 1;
        true
    }
}

/// The places before `end` where a compressed unit could start, outside the chunks of `found`
/// that are proven (the scan notes those from the first compressed chunk on).
fn unit_starts_before<R: Read + Seek>(
    search: &mut Search<'_, R>,
    found: &Found,
    end: u64,
) -> Vec<u64> {
    let mut proven: Vec<Range<u64>> = found
        .entries
        .iter()
        .filter(|entry| !entry.dropped && entry.verdict.proven)
        .flat_map(|entry| entry.carved.stored.extents().iter().cloned())
        .collect();
    proven.sort_unstable_by_key(|range| range.start);
    let mut starts = Vec::new();
    let mut block = vec![0u8; SCAN_BLOCK_SIZE + lznt1::MAX_SUB_BLOCK_LEN + 2];
    let mut from = 0u64;
    while from < end {
        let to = (from + SCAN_BLOCK_SIZE as u64).min(end);
        if !search.charge(to - from) {
            log::warn!(
                "carving: the places where a cut chunk could go on are looked for from offset \
                 {from}: the source has had its share of decoding"
            );
            break;
        }
        let len = search.read(from, &mut block);
        let block_start = from;
        find_unit_starts(&mut starts, &block[..len], block_start, &mut from, to, 0);
    }
    // Each range is less than two chunks long: any that starts less than that before a place
    // may hold it.
    starts.retain(|&at| {
        let after = proven.partition_point(|range| range.start <= at);
        !proven[..after]
            .iter()
            .rev()
            .take_while(|range| range.start + 2 * EVTX_CHUNK_SIZE as u64 > at)
            .any(|range| range.contains(&at))
    });
    starts
}

/// Decodes the unit at each of `starts` (in order), a sub-block at a time up to the first that
/// holds a record's magic, and keeps the records in that one whose record IDs are in `wanted`.
fn index_units<R: Read + Seek>(
    search: &mut Search<'_, R>,
    starts: &[u64],
    wanted: &[RangeInclusive<u64>],
) -> Index<(u64, u32), u64> {
    /// How much of the source is read at once, at most.
    const WINDOW: usize = 1 << 20;
    /// How many bytes a unit takes, at most: 16 clusters of 4 KiB.
    const UNIT_MAX: usize = CLUSTERS_PER_UNIT * 4096;
    let mut index = Vec::new();
    let mut window = Vec::new();
    let mut window_start = 0u64;
    let mut out = [0u8; SUB_BLOCK_SIZE];
    let finder = memchr::memmem::Finder::new(EVTX_RECORD_MAGIC);
    let spent = |at: u64| {
        log::warn!(
            "carving: the places where a cut chunk could go on are looked at up to offset {at}: \
             the source has had its share of decoding"
        );
    };
    'units: for (n, &start) in starts.iter().enumerate() {
        if start < window_start || start + UNIT_MAX as u64 > window_start + window.len() as u64 {
            // Up to the end of the last unit that fits in a window, so that units far apart
            // are read alone.
            let len = starts[n..]
                .iter()
                .take_while(|&&next| next - start + UNIT_MAX as u64 <= WINDOW as u64)
                .last()
                .map_or(UNIT_MAX, |&last| (last - start) as usize + UNIT_MAX);
            if !search.charge(len as u64) {
                spent(start);
                break;
            }
            window.resize(len, 0);
            let held = search.read(start, &mut window);
            window.truncate(held);
            window_start = start;
        }
        let mut input = &window[(start - window_start) as usize..];
        for sub_block in 0..CLUSTERS_PER_UNIT {
            if index.len() >= MAX_INDEXED || !search.charge(SUB_BLOCK_SIZE as u64) {
                spent(start);
                break 'units;
            }
            let Ok(taken) = lznt1::decode_sub_block(input, &mut out) else {
                continue 'units;
            };
            input = &input[taken..];
            let mut any = false;
            for at in finder.find_iter(&out) {
                let Some(id) = bytes::read_u64_le(&out, at + 8) else {
                    continue;
                };
                any = true;
                if in_ranges(wanted, id) && index.len() < MAX_INDEXED {
                    let offset = sub_block * SUB_BLOCK_SIZE + at;
                    index.push(((id, offset as u32), start));
                }
            }
            if any {
                break;
            }
        }
    }
    Index::new(index)
}

/// Where the records that follow a break must be: the record ID of a record, and where it is
/// in the chunk. When the record at the break has a size, the next one is where it ends; the
/// record at the break itself may also start right at the break.
fn keys(chain: &Chain, header: &EvtxChunkHeader) -> Vec<(u64, usize)> {
    let mut keys = Vec::with_capacity(2);
    // Past the last record ID, which can be `u64::MAX`, no record follows.
    if chain.next_id < header.first_event_record_id {
        return keys;
    }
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

/// A piece of a chunk being put together: where it starts in the chunk's data, and in the
/// source.
#[derive(Debug, Clone, Copy)]
struct Piece {
    at: usize,
    from: u64,
}

/// A chunk being put together: its data so far, from the pieces of the source. Its bytes as
/// they are for a raw chunk, up to its free space, its LZNT1 data for a compressed one, as much
/// as decoding a chunk looks at.
#[derive(Debug, Clone, Default)]
struct Joined {
    pieces: Vec<Piece>,
    input: Vec<u8>,
}

impl Joined {
    /// Makes `out` the pieces up to `at` in the data, then the source from `from`.
    fn splice_into<R: Read + Seek>(
        &self,
        search: &mut Search<'_, R>,
        at: usize,
        from: u64,
        out: &mut Joined,
    ) {
        out.pieces.clear();
        out.pieces
            .extend(self.pieces.iter().filter(|piece| piece.at < at));
        out.pieces.push(Piece { at, from });
        out.input.clear();
        out.input.extend_from_slice(&self.input[..at]);
        out.input.resize(self.input.len(), 0);
        search.read(from, &mut out.input[at..]);
    }

    /// Where the first `len` bytes of the data are in the source.
    fn extents(&self, len: usize) -> Vec<Range<u64>> {
        let mut extents = Vec::with_capacity(self.pieces.len());
        for (n, piece) in self.pieces.iter().enumerate() {
            let end = self.pieces.get(n + 1).map_or(len, |next| next.at).min(len);
            if end > piece.at {
                extents.push(piece.from..piece.from + (end - piece.at) as u64);
            }
        }
        extents
    }
}

/// A way of going on with a cut chunk at a break: its data from `from` in the source on, from
/// `at` in the data, decoded with `units` when it is compressed. It is a lead when its records
/// follow each other past `past`.
#[derive(Debug, Clone, Copy)]
struct Splice {
    at: usize,
    from: u64,
    units: Option<Units>,
    past: usize,
}

impl Splice {
    /// Which piece of the source goes on with the chunk: how far its bytes are from where they
    /// are in the chunk's data. Splices of the same piece at other places have the same shift.
    fn shift(&self) -> i128 {
        i128::from(self.from) - self.at as i128
    }
}

/// What a way of going on with a cut chunk showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Weight {
    /// It proves the chunk.
    Proven,
    /// It proves the chunk by its records alone, as one without a CRC32 (see [`Verdict`]): the
    /// other ways at this break are weighed too, and when another one does as well with other
    /// bytes, neither is taken.
    ProvenByRecords,
    /// Its records go on further than those of any other tried so far at this break.
    Lead,
    Nothing,
    /// The budget or the tries are spent: nothing more is tried.
    Spent,
}

/// The best way of going on at a break, when none is proven.
struct Lead {
    joined: Joined,
    units: Option<Units>,
    chain: Chain,
    decoded: Option<Decoded>,
}

/// Where a unit that goes on with a cut compressed chunk is in the chunk.
#[derive(Debug, Clone, Copy)]
enum Anchor {
    /// The unit after the one that the break is in.
    AfterBreak,
    /// The unit that holds the chunk's last 4 KiB, which the next chunk of the log starts in.
    Last,
}

/// A cut chunk at one of its breaks: what goes on with it is looked for.
struct Break<'h> {
    /// Where its data starts in the source.
    offset: u64,
    header: &'h EvtxChunkHeader,
    compressed: bool,
    /// Its data up to the break and past it, from where it was.
    joined: Joined,
    /// How its units follow each other, when it is compressed and that is known.
    units: Option<Units>,
    /// How far its records follow each other up to the break.
    chain: Chain,
    /// What `joined` decodes to with each way of laying out its units tried at this break.
    decoded: Vec<(Units, Decoded)>,
    lead: Option<Lead>,
    proven: Option<(Joined, Option<Units>)>,
    /// When its records alone prove `proven`: where its piece goes on (as for [`Splice::shift`]),
    /// and the chunk it makes.
    proven_by_records: Option<(i128, Vec<u8>)>,
    /// The way being tried, and what it decodes to.
    trial: Joined,
    chunk: Vec<u8>,
    /// The source before a unit that goes on with the chunk.
    window: Vec<u8>,
}

/// Puts together the cut chunk whose data starts at `offset`, compressed as `layout`, whose
/// records follow each other as `chain` up to the break.
fn put_together<R: Read + Seek>(
    search: &mut Search<'_, R>,
    offset: u64,
    layout: Option<Layout>,
    header: &EvtxChunkHeader,
    chain: Chain,
) -> Option<Stored> {
    search.tries = MAX_TRIES;
    let compressed = layout.is_some();
    let len = if compressed {
        compressed::MAX_INPUT_LEN
    } else {
        header.free_space_offset as usize
    };
    if !search.charge(len as u64) {
        return None;
    }
    let Scratch {
        mut joined,
        trial,
        mut chunk,
        window,
    } = std::mem::take(&mut search.scratch);
    joined.pieces.clear();
    joined.pieces.push(Piece {
        at: 0,
        from: offset,
    });
    joined.input.clear();
    joined.input.resize(len, 0);
    search.read(offset, &mut joined.input);
    chunk.resize(EVTX_CHUNK_SIZE, 0);
    // The scan takes the cluster size that decodes the most bytes of whole records. When the
    // records that follow each other end in the first unit, a unit from elsewhere can decode
    // whole records with another cluster size, at other places in the chunk: then the cluster
    // size is not known.
    let units = layout
        .and_then(|layout| layout.units)
        .filter(|units| chain.end > first_unit_len(units.clusters.size));
    let mut at = Break {
        offset,
        header,
        compressed,
        trial,
        joined,
        units,
        chain,
        decoded: Vec::new(),
        lead: None,
        proven: None,
        proven_by_records: None,
        chunk,
        window,
    };
    let stored = at.run(search);
    search.scratch = Scratch {
        joined: at.joined,
        trial: at.trial,
        chunk: at.chunk,
        window: at.window,
    };
    stored
}

impl Break<'_> {
    /// Looks for the pieces that go on with the chunk, break after break, up to
    /// [`MAX_FRAGMENTS`]: those that prove it.
    fn run<R: Read + Seek>(&mut self, search: &mut Search<'_, R>) -> Option<Stored> {
        let header = self.header;
        let len = self.joined.input.len();
        // Where the records stop, as the units are taken to be.
        if self.compressed {
            // With the cluster size not known, the chunk's records end in its first unit with
            // any: decoded as with 4 KiB clusters, its first unit is all there is.
            self.decoded(search, self.units.unwrap_or(Units::FIRST_UNIT))?;
        } else {
            self.chunk[..len].copy_from_slice(&self.joined.input);
            self.chunk[len..].fill(0);
        }
        self.chain = verdict(&self.chunk, header).chain;
        // The units that the next chunk of the log starts in.
        let next_chunk_units: Vec<u64> = if self.compressed {
            let next_id = header.last_event_record_id.wrapping_add(1);
            let next_chunks: Vec<u64> = search
                .next_chunks
                .get((next_id, true, 0))
                .copied()
                .take(MAX_PLACES)
                .collect();
            next_chunks
                .into_iter()
                .flat_map(|next_chunk| unit_before(search, next_chunk))
                .collect()
        } else {
            Vec::new()
        };
        for _ in 1..MAX_FRAGMENTS {
            match self.look(search, &next_chunk_units) {
                Weight::Proven | Weight::ProvenByRecords => {
                    let (joined, units) = self.proven.take()?;
                    return self.finish(&joined, units);
                }
                Weight::Spent => return None,
                Weight::Lead | Weight::Nothing => {}
            }
            let lead = self.lead.take()?;
            self.decoded.clear();
            if let (Some(units), Some(decoded)) = (lead.units, lead.decoded) {
                self.decoded.push((units, decoded));
            }
            self.trial = std::mem::replace(&mut self.joined, lead.joined);
            self.units = lead.units.or(self.units);
            self.chain = lead.chain;
        }
        None
    }

    /// Tries each way of going on with the chunk at this break: those the record after the
    /// break shows, then, for a compressed chunk, those that start at a unit further on.
    fn look<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        next_chunk_units: &[u64],
    ) -> Weight {
        let splices = if self.compressed {
            match self.between_units(search) {
                Some(splices) => splices,
                None => return Weight::Spent,
            }
        } else {
            self.raw_splices(search)
        };
        let weight = self.weigh_all(search, splices);
        if matches!(weight, Weight::Proven | Weight::Spent) || !self.compressed {
            return weight;
        }
        // A unit that goes on with the records after a break between units can also come after
        // a break inside a unit, with the end of the broken unit wrong: its lead does not keep
        // the search for the data after a break inside the unit from running. Each anchor is
        // tried in turn until one gives a lead.
        let after_break = self.units_after_break(search);
        for (anchors, which) in [
            (after_break.as_slice(), Anchor::AfterBreak),
            (next_chunk_units, Anchor::Last),
        ] {
            let lead = self.lead_end();
            for &anchor in anchors {
                let Some(splices) = self.anchored(search, anchor, which) else {
                    return Weight::Spent;
                };
                let weight = self.weigh_all(search, splices);
                if weight == Weight::Proven || weight == Weight::Spent {
                    return weight;
                }
                if self.lead_end() != lead {
                    break;
                }
            }
        }
        Weight::Nothing
    }

    fn lead_end(&self) -> Option<usize> {
        self.lead.as_ref().map(|lead| lead.chain.end)
    }

    /// Weighs each of `splices`, up to the first that proves the chunk by its events CRC32.
    /// One proven by its records alone is taken only when no other one is, with other bytes.
    fn weigh_all<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        splices: Vec<Splice>,
    ) -> Weight {
        let mut any = Weight::Nothing;
        for splice in splices {
            match self.weigh(search, splice) {
                weight @ (Weight::Proven | Weight::Spent) => return weight,
                Weight::ProvenByRecords => any = Weight::ProvenByRecords,
                Weight::Lead if any != Weight::ProvenByRecords => any = Weight::Lead,
                Weight::Lead | Weight::Nothing => {}
            }
        }
        match any {
            Weight::ProvenByRecords => Weight::Proven,
            any => any,
        }
    }

    /// Weighs the chunk that `splice` makes: proven, or a lead when its records follow each
    /// other past `splice.past`, further than the best lead so far.
    fn weigh<R: Read + Seek>(&mut self, search: &mut Search<'_, R>, splice: Splice) -> Weight {
        let cost = if self.compressed {
            EVTX_CHUNK_SIZE
        } else {
            self.joined.input.len()
        };
        if !search.spend(cost) {
            return Weight::Spent;
        }
        self.joined
            .splice_into(search, splice.at, splice.from, &mut self.trial);
        let decoded = match splice.units {
            Some(units) if self.compressed => Some(decode(
                &self.trial.input,
                self.offset,
                units,
                &mut self.chunk,
            )),
            _ => {
                let len = self.trial.input.len();
                self.chunk[..len].copy_from_slice(&self.trial.input);
                self.chunk[len..].fill(0);
                None
            }
        };
        let verdict = verdict(&self.chunk, self.header);
        if verdict.proven && verdict.crc32_matches {
            self.proven = Some((self.trial.clone(), splice.units));
            self.proven_by_records = None;
            return Weight::Proven;
        }
        if verdict.proven {
            return match &self.proven_by_records {
                None => {
                    self.proven = Some((self.trial.clone(), splice.units));
                    self.proven_by_records = Some((splice.shift(), self.chunk.clone()));
                    Weight::ProvenByRecords
                }
                // The same piece, broken off elsewhere in the cut record: the record's bytes
                // between the two places are not checked, so neither is more proven. Or a copy
                // of the same piece, as in a copy of the log.
                Some((shift, chunk)) if *shift == splice.shift() || *chunk == self.chunk => {
                    Weight::Nothing
                }
                Some(_) => {
                    log::info!(
                        "carving: the chunk at offset {} is not put together: more than one \
                         piece of the source fits its records, and it has no CRC32 to tell \
                         which",
                        self.offset
                    );
                    Weight::Spent
                }
            };
        }
        let end = verdict.chain.end;
        if end <= splice.past || self.lead_end().is_some_and(|lead| end <= lead) {
            return Weight::Nothing;
        }
        let lead = Lead {
            joined: std::mem::take(&mut self.trial),
            units: splice.units,
            chain: verdict.chain,
            decoded,
        };
        if let Some(old) = self.lead.replace(lead) {
            self.trial = old.joined;
        }
        Weight::Lead
    }

    /// What the chunk's data decodes to with `units`: decoded once at each break. `None` when
    /// the budget is spent.
    fn decoded<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        units: Units,
    ) -> Option<Decoded> {
        if let Some(&(_, decoded)) = self.decoded.iter().find(|(way, _)| *way == units) {
            return Some(decoded);
        }
        if !search.spend(EVTX_CHUNK_SIZE) {
            return None;
        }
        let decoded = decode(&self.joined.input, self.offset, units, &mut self.chunk);
        self.decoded.push((units, decoded));
        Some(decoded)
    }

    /// The ways of going on with a raw chunk: where a lone record with the ID of a record after
    /// the break is, or where the next chunk of the log starts.
    fn raw_splices<R: Read + Seek>(&self, search: &Search<'_, R>) -> Vec<Splice> {
        let header = self.header;
        let fso = header.free_space_offset as usize;
        let chain = self.chain;
        let Some(&last) = self.joined.pieces.last() else {
            return Vec::new();
        };
        // Where the sectors are, in the source: the chunk starts at one. A place that is
        // `place_at` into the chunk is at `phase(place_at)` in its sector.
        let grid = self.offset % SECTOR as u64;
        let phase = |place_at: usize| sector_phase(grid + place_at as u64);
        let after_last = (last.at + 1).next_multiple_of(SECTOR);
        let mut splices = Vec::new();
        // Each way that the piece that holds `place`, which is at `place_at` in the chunk, can
        // start: at a sector of the chunk from `first` up to `last_at`.
        let mut push = |place: u64, place_at: usize, first: usize, last_at: usize| {
            for at in (first.next_multiple_of(SECTOR)..=last_at).step_by(SECTOR) {
                let Some(from) = place.checked_sub((place_at - at) as u64) else {
                    continue;
                };
                // Not the bytes it already has from the last piece.
                if from == last.from + (at - last.at) as u64 || from >= search.source_len {
                    continue;
                }
                let past = chain.end.max(at);
                splices.push(Splice {
                    at,
                    from,
                    units: None,
                    past,
                });
            }
        };
        for (id, record_at) in keys(&chain, header) {
            if record_at >= fso || record_at < chain.end {
                continue;
            }
            // The break is at a sector, past the records that follow each other, or at the
            // record when the piece starts with it.
            let first = if record_at == chain.end {
                chain.end
            } else {
                chain.end.next_multiple_of(SECTOR)
            };
            let places = search.lone.get((id, phase(record_at)));
            for &place in places.take(MAX_PLACES) {
                push(place, record_at, first.max(after_last), record_at);
            }
        }
        // The next chunk of the log, when the last piece goes on up to it: the break is in the
        // record that follows the last one whole, or in its header.
        let last_at = (chain.end + chain.cut_size.unwrap_or(0))
            .max(chain.end + EVTX_RECORD_HEADER_SIZE)
            .min(fso - 1);
        let first = chain.end.next_multiple_of(SECTOR).max(after_last);
        let next_id = header.last_event_record_id.wrapping_add(1);
        let next_chunks = search
            .next_chunks
            .get((next_id, false, phase(EVTX_CHUNK_SIZE)));
        for &place in next_chunks.take(MAX_PLACES) {
            push(place, EVTX_CHUNK_SIZE, first, last_at);
        }
        splices
    }

    /// The ways of going on with a compressed chunk after a break between units: a unit that
    /// holds the record after the break where the chunk's next unit would hold it. `None` when
    /// the budget is spent.
    fn between_units<R: Read + Seek>(&mut self, search: &mut Search<'_, R>) -> Option<Vec<Splice>> {
        let mut splices = Vec::new();
        for (id, record_at) in keys(&self.chain, self.header) {
            // Where the unit would start in the chunk, and the ways its units can be.
            let min_at = self.chain.end.max(SUB_BLOCK_SIZE);
            // Each unit size is a multiple of the smallest, so a unit of any of them starts at
            // one of these places.
            let unit_ats = (1..=EVTX_CHUNK_SIZE / SMALLEST_UNIT)
                .map(|n| n * SMALLEST_UNIT - CHUNK_IN_UNIT)
                .filter(|&unit_at| unit_at >= min_at && unit_at <= record_at);
            let mut places: Vec<(u64, usize)> = Vec::new();
            for unit_at in unit_ats {
                let Ok(offset) = u32::try_from(record_at - unit_at) else {
                    continue;
                };
                places.extend(
                    search
                        .units
                        .get((id, offset))
                        .take(MAX_LOOKED)
                        .filter(|&&unit| {
                            ways(self.units, unit).any(|way| starts_unit(way, unit_at))
                        })
                        .map(|&unit| (unit, unit_at))
                        .take(MAX_PLACES - places.len()),
                );
                if places.len() == MAX_PLACES {
                    break;
                }
            }
            for (unit, unit_at) in places {
                for way in ways(self.units, unit).filter(|&way| starts_unit(way, unit_at)) {
                    // Where that unit starts in the data as it is, which goes on elsewhere
                    // there.
                    let decoded = self.decoded(search, way)?;
                    if let Some(&(at, _)) = decoded
                        .unit_starts()
                        .iter()
                        .find(|&&(_, out)| out == unit_at)
                    {
                        splices.push(Splice {
                            at,
                            from: unit,
                            units: Some(way),
                            past: record_at,
                        });
                    }
                }
            }
        }
        Some(splices)
    }

    /// The units that hold a record past the record that the break cut, in order of where they
    /// are.
    fn units_after_break<R: Read + Seek>(&self, search: &Search<'_, R>) -> Vec<u64> {
        let first = self.chain.next_id.saturating_add(1);
        let last = self.header.last_event_record_id;
        if first > last {
            return Vec::new();
        }
        let mut places = Vec::new();
        for &unit in search
            .units
            .range((first, 0)..=(last, u32::MAX))
            .take(MAX_LOOKED)
        {
            if places.len() == MAX_PLACES {
                break;
            }
            if !places.contains(&unit) && ways(self.units, unit).next().is_some() {
                places.push(unit);
            }
        }
        places.sort_unstable();
        places
    }

    /// The ways of going on with the chunk up to the unit that starts at `anchor` in the source,
    /// which is `which` of the chunk's units. The break is in the unit that holds the end of the
    /// records that follow each other, at a cluster boundary, and the data after it is in the
    /// clusters before the anchor: the sub-blocks of the units from the break on must end where
    /// the anchor starts. `None` when the budget is spent.
    fn anchored<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        anchor: u64,
        which: Anchor,
    ) -> Option<Vec<Splice>> {
        // The units from the break on take at most a chunk's length.
        let window_start = anchor.saturating_sub(EVTX_CHUNK_SIZE as u64);
        self.window.resize((anchor - window_start) as usize + 2, 0);
        let held = search.read(window_start, &mut self.window);
        self.window.truncate(held);
        let mut splices = Vec::new();
        let ways: Vec<Units> = ways(self.units, anchor).collect();
        for way in ways {
            let size = way.clusters.unit_size();
            // The break is in the unit where the record cut by it starts, or in one that the
            // rest of that record would be in.
            let unit_of = |at: usize| (at + CHUNK_IN_UNIT) / size;
            let first = unit_of(self.chain.end);
            let last = unit_of(self.chain.end + self.chain.cut_size.unwrap_or(1) - 1);
            for broken in first..=last {
                let anchor_unit = match which {
                    Anchor::AfterBreak => broken + 1,
                    Anchor::Last => EVTX_CHUNK_SIZE / size,
                };
                if anchor_unit <= broken || anchor_unit * size > EVTX_CHUNK_SIZE {
                    continue;
                }
                let decoded = self.decoded(search, way)?;
                let Some(&(unit_in, _)) = decoded.unit_starts().get(broken) else {
                    continue;
                };
                let walk = Walk {
                    joined: &self.joined,
                    offset: self.offset,
                    units: way,
                    unit_in,
                    units_from: broken,
                    units_to: anchor_unit,
                    window: &self.window,
                    window_start,
                };
                walk.splices(
                    search,
                    anchor,
                    anchor_unit - broken,
                    self.chain.end,
                    &mut splices,
                );
            }
        }
        Some(splices)
    }

    /// The pieces of the chunk that `joined` and `units` prove: up to its free space for a raw
    /// chunk; for a compressed one, as many as its decode up to the end of the unit that holds
    /// its free space looks at.
    fn finish(&mut self, joined: &Joined, units: Option<Units>) -> Option<Stored> {
        let fso = self.header.free_space_offset as usize;
        if !self.compressed {
            return Stored::new(joined.extents(fso), None);
        }
        let units = units?;
        let mut layout = Layout::new(Some(units), unit_end(units.clusters, fso));
        layout.decode(
            &joined.input,
            self.offset,
            &mut Prefix::default(),
            &mut self.chunk,
        );
        Stored::new(joined.extents(layout.read_len), Some(layout))
    }
}

/// Decodes the compressed chunk whose LZNT1 data is `input`, from `offset` in the source, with
/// `units`, into `chunk`.
fn decode(input: &[u8], offset: u64, units: Units, chunk: &mut [u8]) -> Decoded {
    Layout::new(Some(units), EVTX_CHUNK_SIZE).decode(input, offset, &mut Prefix::default(), chunk)
}

/// Whether a unit of `units` starts at `unit_at` in a compressed chunk.
fn starts_unit(units: Units, unit_at: usize) -> bool {
    (unit_at + CHUNK_IN_UNIT).is_multiple_of(units.clusters.unit_size())
}

/// The ways that the clusters can be, for a unit that starts at `unit` in the source: those of
/// `units` when they are known and the unit is at a cluster boundary of them, else each cluster
/// size with the phase that the unit gives, and each way of reading an end marker on a
/// boundary.
fn ways(units: Option<Units>, unit: u64) -> impl Iterator<Item = Units> {
    let known = units.filter(|units| units.clusters.next_boundary(unit) == unit);
    let all = units.is_none().then(|| Units::all_at(unit));
    known.into_iter().chain(all.into_iter().flatten())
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
    /// Each break at a cluster boundary of the first unit walked, with the data after it in the
    /// clusters right before `anchor`, where the walk ends: at most `units` units' worth of them.
    fn splices<R: Read + Seek>(
        &self,
        search: &mut Search<'_, R>,
        anchor: u64,
        units: usize,
        past: usize,
        splices: &mut Vec<Splice>,
    ) {
        let cluster = self.units.clusters.size as usize;
        let size = self.units.clusters.unit_size();
        let most = units * size;
        let first_break = self
            .units
            .clusters
            .next_boundary(self.offset + self.unit_in as u64 + 1);
        let breaks = (first_break - self.offset..)
            .step_by(cluster)
            .map(|at| at as usize)
            .take_while(|&at| at <= self.unit_in + size && at <= self.joined.input.len());
        for at in breaks {
            for clusters in 1..=most / cluster {
                let Some(from) = anchor.checked_sub((clusters * cluster) as u64) else {
                    break;
                };
                if from < self.window_start || !search.charge(64) {
                    break;
                }
                if self.end(at, from) == Some(at + clusters * cluster) {
                    splices.push(Splice {
                        at,
                        from,
                        units: Some(self.units),
                        past,
                    });
                }
            }
        }
    }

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
        let window_end = self.window_start + self.window.len() as u64;
        let data_len = at_break + window_end.checked_sub(from)? as usize;
        let clusters = self.units.clusters;
        let size = clusters.unit_size();
        let mut at = self.unit_in;
        for unit in self.units_from..self.units_to {
            let first = unit == 0;
            let wanted = if first {
                first_unit_len(clusters.size)
            } else {
                size
            };
            let shape = lznt1::unit_shape(header, data_len, at, clusters, wanted, first);
            let compressed = match shape.kind {
                UnitKind::Compressed | UnitKind::Ended => {
                    at = shape.end;
                    true
                }
                // A unit after the first whose headers do not hold up is stored as it is.
                UnitKind::Stored if !first => {
                    at += size;
                    false
                }
                _ => return None,
            };
            at = self.units.next_unit(self.offset, at, compressed, header).0;
        }
        Some(at)
    }
}

/// Where the compression unit that the compressed chunk whose data starts at `next_chunk`
/// starts in may start: a sector whose sub-block ends where that chunk's data starts.
fn unit_before<R: Read + Seek>(search: &mut Search<'_, R>, next_chunk: u64) -> Vec<u64> {
    let start = next_chunk.saturating_sub(lznt1::MAX_SUB_BLOCK_LEN as u64);
    let mut window = vec![0u8; (next_chunk - start) as usize];
    search.read(start, &mut window);
    (start.next_multiple_of(SECTOR as u64)..next_chunk)
        .step_by(SECTOR)
        .filter(|&at| {
            lznt1::sub_block_len(&window[(at - start) as usize..])
                .is_some_and(|len| at + len as u64 == next_chunk)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chunk_starts_kept_are_bounded() {
        let mut after = AfterScan::default();
        for n in 0..MAX_CHUNK_STARTS as u64 + 10 {
            after.note_chunk_start(ChunkStart {
                first_id: n,
                offset: n * 512,
                compressed: false,
            });
        }
        assert_eq!(after.chunk_starts.len(), MAX_CHUNK_STARTS);
        assert!(after.chunk_starts_full);
    }
}
