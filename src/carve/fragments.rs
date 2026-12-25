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
//! In a compressed chunk, the ways of going on after a break between units are few, and those
//! after a break inside a unit are many: more than the tries that a chunk has, when many units
//! hold its records. So where a break has a lead of the first kind, the leads of that kind
//! alone are followed first, break after break, and the chunk is taken if they prove it. That
//! has a few tries of its own. When they do not prove the chunk, the search is back at that
//! break, and weighs the ways after a break inside a unit there, with the tries that it had.
//!
//! A chunk put together this way is kept only when it is proven: its events CRC32 matches the
//! bytes put together, or, if its flags say that it has no CRC32, its records follow each other
//! from its header to its free space, with each record ID one more than the one before, from the
//! first to the last that its header names. Nothing else is taken for proof: a chunk whose events
//! CRC32 is wrong (stale, as in a log that was not closed) is not put together, as a piece that
//! fits its records but not its CRC32 could be another chunk's. A chunk put together is kept up
//! to its free space: its slack is not. A cut chunk that is a copy of a chunk that is proven,
//! found whole or put together, is dropped only if its whole records also agree past the
//! break. A cut chunk that is not put together keeps the records that can still be read.
//!
//! Each lone record comes out once: one in the bytes of a chunk that is kept stored as it is
//! (its pieces, put together or not) is that chunk's, and is dropped (see
//! [`Found::without_owned`]); the others stay lone records.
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
//! Where the pieces of two chunks of a log meet, the end of a record of the second chunk can end
//! the record that the break cut in the first, when both have the same size at the same place:
//! that record then holds up, and what follows it is not the chunk's next record (see
//! `Chain::own_record`). So unless the chunk's next record starts after the last record that
//! holds up, that record counts as cut too: the break is looked for from where it starts, and
//! where it ends does not show where the units of a compressed chunk are.
//!
//! The search has a budget: the decoding that a source is allowed (see the
//! [module docs](super)), and [`MAX_TRIES`] joins for each cut chunk, with [`FOLLOW_TRIES`]
//! more for following the leads between units of a compressed one, so its time grows with the
//! source. Those joins are charged to that decoding. Each chunk is in at most 8 pieces.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::ops::{Range, RangeInclusive};

use super::compressed::{self, CHUNK_IN_UNIT, Layout, first_unit_len, unit_end};
use super::lone::FoundRecord;
use super::lznt1::{
    self, CLUSTERS_PER_UNIT, Decoded, Prefix, SUB_BLOCK_SIZE, UnitKind, UnitShape, Units,
};
use super::stored::{Compressed, Stored};
use super::{Found, Intact, SCAN_BLOCK_SIZE, SECTOR, find_unit_starts, read_or_zero};
use crate::evtx_chunk::{Chain, EvtxChunkHeader, verdict};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC};
use crate::utils::bytes;

/// How many pieces of the source a chunk is put together from, at most.
const MAX_FRAGMENTS: usize = 8;
/// How many ways of putting a cut chunk together are decoded or checked, at most, apart from
/// the [`FOLLOW_TRIES`].
const MAX_TRIES: usize = 64;
/// How many more ways are decoded or checked, at most, where the leads between units alone are
/// followed before the other ways at a break are weighed (see
/// [`Break::follow_between_units`]). These tries are
/// that step's own: when it leads nowhere, the other ways have every try that they had before
/// it. A chunk in [`MAX_FRAGMENTS`] pieces that each start with a unit takes 6 of them.
const FOLLOW_TRIES: usize = 16;
/// How many places that may go on with a cut chunk are tried for each record that shows where,
/// of those at a cluster boundary of the chunk: a crafted source can hold a record ID anywhere.
const MAX_PLACES: usize = 16;
const _: () = assert!(MAX_PLACES <= u16::BITS as usize); // One bit per entry in Cut::compared.
/// How many records found in units are looked at, at most, for one way that a cut chunk could
/// go on: copies of a log can hold the same records many times, and a crafted source can hold
/// them without end.
const MAX_LOOKED: usize = 1024;
/// The size of the smallest compression unit: 16 clusters of 512 bytes. Every unit size is a
/// multiple of it.
const SMALLEST_UNIT: usize = CLUSTERS_PER_UNIT * 512;
/// How many records in the units that may go on with a cut chunk are kept, at most.
const MAX_INDEXED: usize = 1 << 20;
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
    /// Searches that stopped at the byte or per-chunk attempt limit.
    pub(super) limited: usize,
    /// How many records and chunks found elsewhere in the source were looked at as ways of
    /// going on with a cut chunk: the work of the search, which a crafted source must not make
    /// grow faster than the source.
    pub(super) looked: u64,
}

/// Stores the chunk of entry `index` of `found` as `stored`, of which its free space is held,
/// when its bytes there prove it (see [`Verdict`](crate::evtx_chunk::Verdict)): in the place of
/// the entry, or dropped with it when it is a copy of a chunk kept (see [`Found::store`]). Gives
/// where the chunk is kept, when it was proven. A read error is not a proof.
fn install<R: Read + Seek>(
    found: &mut Found,
    search: &mut Search<'_, R>,
    index: usize,
    stored: Stored,
    header: &EvtxChunkHeader,
) -> Option<usize> {
    let held = header.free_space_offset as usize;
    // The successful trial has paid for this join. Confirm its exact extents
    // once (a search read may fill holes with zeros), even on the last try.
    if !search.read_exact_chunk(&stored, held) {
        return None;
    }
    let chunk = &search.scratch.chunk;
    let verdict = verdict(chunk, header);
    if !verdict.proven {
        return None;
    }
    log::info!(
        "carving: the chunk at offset {} is put together from {} pieces of the source: {:?}",
        stored.offset(),
        stored.extents().len(),
        stored.extents()
    );
    let entry = found.entry(stored, held, chunk, header, &verdict);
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
    let mut cut: Vec<_> = (0..found.entries.len())
        .filter(|&n| is_cut(found, n))
        .map(|index| Cut {
            index,
            compared: 0,
            limited: false,
        })
        .collect();
    if cut.is_empty() {
        return outcome;
    }
    // The record IDs that the cut chunks want, raw and compressed, and those of the chunks
    // that come after them in their logs.
    let mut wanted: [Vec<RangeInclusive<u64>>; 2] = [Vec::new(), Vec::new()];
    let mut after_cut = HashSet::new();
    for cut in &cut {
        let entry = &found.entries[cut.index];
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
        limited: false,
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
        // The scan notes no place past that many either.
        search.limited |= after.unit_starts.len() >= MAX_UNIT_STARTS;
        starts.extend(after.unit_starts);
        search.units = index_units(&mut search, &starts, &compressed_ids);
    }
    // Whether a limit left units out of that list: the search of a cut compressed chunk looks
    // among those listed, so it has then not looked everywhere, even when no limit stops it.
    let units_cut_short = std::mem::take(&mut search.limited);

    // Only the first MAX_PLACES proven chunks per header are ever compared.
    // Bound insertion as well as reads when many headers share one CRC32.
    let mut proven: HashMap<u32, Vec<usize>> = HashMap::new();
    for (n, entry) in found.entries.iter().enumerate() {
        // Slack is outside a join. Compare the live bytes once, even when
        // several complete copies have different deleted records.
        if entry.verdict.proven && found.seen.get(&entry.identity) == Some(&n) {
            let twins = proven.entry(entry.head_crc).or_default();
            if twins.len() < MAX_PLACES {
                twins.push(n);
            }
        }
    }
    for cut in &mut cut {
        let index = cut.index;
        if found.entries[index].dropped {
            continue;
        }
        search.limited = false;
        if copy_of_proven(found, &proven, &mut search, cut) {
            found.remove(index);
            outcome.copies += 1;
            continue;
        }
        // A comparison that a limit stopped leaves a copy in place, and none of its records
        // out: only the search for the rest of the chunk is what `search_stopped` is about.
        let comparison_stopped = std::mem::take(&mut search.limited);
        let entry = &found.entries[index];
        let header = entry.header.clone();
        if let Some(stored) = put_together(
            &mut search,
            entry.carved.stored.offset(),
            entry.carved.stored.layout(),
            &header,
            entry.verdict.chain,
        ) && let Some(kept) = install(found, &mut search, index, stored, &header)
        {
            if found.entries[index].dropped {
                outcome.copies += 1;
            } else {
                outcome.joined += 1;
            }
            let twins = proven.entry(found.entries[kept].head_crc).or_default();
            if twins.len() < MAX_PLACES && !twins.contains(&kept) {
                twins.push(kept);
            }
        } else {
            // What `CarvedChunk::search_stopped` says: a limit stopped this search, or left
            // units out of those that the search of a compressed chunk looks among.
            let carved = &mut found.entries[index].carved;
            carved.search_stopped =
                search.limited || (carved.stored.layout().is_some() && units_cut_short);
            cut.limited = comparison_stopped || carved.search_stopped;
        }
    }
    // A later join may prove an earlier copy. Count each unresolved cut once,
    // even when both searches ran out of budget.
    for mut cut in cut {
        if !is_cut(found, cut.index) {
            continue;
        }
        search.limited = cut.limited;
        if copy_of_proven(found, &proven, &mut search, &mut cut) {
            found.remove(cut.index);
            outcome.copies += 1;
        } else if search.limited {
            outcome.limited += 1;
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

struct Cut {
    index: usize,
    /// One bit per successful read. Joins only append to the candidate list.
    compared: u16,
    /// A limit stopped the search for the rest of the chunk, or a comparison with a proven
    /// copy of it.
    limited: bool,
}

/// A cut copy must agree with a proven one up to the break and on every whole
/// record after it. Damage or an out-of-sequence ID can break the chain even
/// when the parser can still read records past it.
fn copy_of_proven<R: Read + Seek>(
    found: &Found,
    proven: &HashMap<u32, Vec<usize>>,
    search: &mut Search<'_, R>,
    cut: &mut Cut,
) -> bool {
    let entry = &found.entries[cut.index];
    let Some(candidates) = proven.get(&entry.head_crc) else {
        return false;
    };
    let compared = cut.compared;
    let mut twins = candidates
        .iter()
        .enumerate()
        .filter(|(i, _)| compared & (1 << i) == 0)
        .map(|(i, &n)| (i, &found.entries[n]))
        .filter(|(_, twin)| !twin.dropped && twin.verdict.proven)
        .peekable();
    if twins.peek().is_none() || !search.read_chunk(&entry.carved.stored, entry.carved.held) {
        return false;
    }
    // Both buffers are resized before reuse. Keep the cut in the spare one.
    std::mem::swap(&mut search.scratch.chunk, &mut search.scratch.window);
    let end = entry.verdict.chain.end;
    twins.any(|(i, twin)| {
        search.copies_looked += 1;
        if !search.read_chunk(&twin.carved.stored, twin.carved.held) {
            return false;
        }
        cut.compared |= 1 << i;
        let cut_bytes = &search.scratch.window;
        let whole = &search.scratch.chunk;
        cut_bytes[..end] == whole[..end]
            && compressed::whole_records(cut_bytes, &entry.header)
                .all(|r| r.end <= end || cut_bytes[r.clone()] == whole[r])
    })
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
    /// Whether a limit has refused work since this was last reset: first the listing of the
    /// units that may go on with the cut compressed chunks, then a comparison or join on the
    /// current chunk.
    limited: bool,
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

    /// Charge each candidate comparison before doing any I/O.
    fn read_chunk(&mut self, stored: &Stored, held: usize) -> bool {
        let cost = stored
            .layout()
            .map_or(0, |layout| layout.read_len)
            .max(EVTX_CHUNK_SIZE);
        self.charge(cost as u64) && self.read_exact_chunk(stored, held)
    }

    fn read_exact_chunk(&mut self, stored: &Stored, held: usize) -> bool {
        let scratch = &mut self.scratch;
        scratch.chunk.resize(EVTX_CHUNK_SIZE, 0);
        stored
            .materialize(
                self.source,
                held,
                EVTX_CHUNK_SIZE,
                &mut scratch.trial.input,
                &mut scratch.chunk,
            )
            .inspect_err(|error| {
                log::warn!(
                    "carving: the chunk at offset {} could not be read again: {error}",
                    stored.offset()
                );
            })
            .is_ok()
    }

    /// Takes `cost` from the budget. False when it is spent.
    fn charge(&mut self, cost: u64) -> bool {
        let Some(left) = self.budget.checked_sub(cost) else {
            self.limited = true;
            return false;
        };
        self.budget = left;
        true
    }

    /// Takes a try, and `cost` from the budget. False when either is spent.
    fn spend(&mut self, cost: usize) -> bool {
        if self.tries == 0 || !self.charge(cost as u64) {
            self.limited = true;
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
    let mut starts = Vec::new();
    let mut block = vec![0u8; SCAN_BLOCK_SIZE + lznt1::MAX_SUB_BLOCK_LEN + 2];
    let mut from = 0u64;
    // No chunk's data is left out here: those of the proven chunks are, below.
    let none = Intact::default();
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
        find_unit_starts(
            &mut starts,
            &block[..len],
            block_start,
            &mut from,
            to,
            &none,
        );
    }
    // No place is noted past that many.
    search.limited |= starts.len() >= MAX_UNIT_STARTS;
    let proven = found.covers(|entry| entry.verdict.proven);
    starts.retain(|&at| !proven(at));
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
    // No record is kept past that many.
    search.limited |= index.len() >= MAX_INDEXED;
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
#[derive(Debug, Default)]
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
        // Where the piece before goes on in the source, there is no break.
        if !out.goes_on(at, from) {
            out.pieces.push(Piece { at, from });
        }
        out.input.clear();
        out.input.extend_from_slice(&self.input[..at]);
        out.input.resize(self.input.len(), 0);
        search.read(from, &mut out.input[at..]);
    }

    /// Whether the data from `at` on is the source from `from` on already: the last piece goes
    /// on there.
    fn goes_on(&self, at: usize, from: u64) -> bool {
        self.pieces
            .last()
            .is_some_and(|last| at >= last.at && last.from + (at - last.at) as u64 == from)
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

/// What a way of going on with a cut chunk showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Weight {
    /// The trial proves the chunk with this compression layout.
    Proven(Option<Units>),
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
    /// Whether the leads between units were followed from this one, in vain (see
    /// [`Break::follow_between_units`]).
    followed: bool,
}

/// A cut chunk as it was at a break, before the search went on from the lead there.
struct Before {
    joined: Joined,
    units: Option<Units>,
    chain: Chain,
    decoded: Vec<(Units, Decoded)>,
    /// The `units` and `decoded` of that lead.
    lead: (Option<Units>, Option<Decoded>),
    followed: bool,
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
    /// The ways that its units can be 16 clusters apart, when it is compressed and `units` is
    /// not known: a log whose file grows can go on so after a break.
    spread: Vec<Units>,
    /// How far its records follow each other up to the break.
    chain: Chain,
    /// What `joined` decodes to with each way of laying out its units tried at this break.
    decoded: Vec<(Units, Decoded)>,
    lead: Option<Lead>,
    /// How many of the [`FOLLOW_TRIES`] are left.
    follow_tries: usize,
    /// Whether the chunk is at this break by a lead that was followed in vain.
    followed: bool,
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
    // The scan takes a cluster size when the records lead past the first unit, or the chunk's
    // last record is in its place there (see `compressed::Score::of`). The search asks for
    // more: the records that follow each other from the header must end past the first unit.
    // And when only the end of the last of them is past it and the chunk's next record does
    // not start there, the cluster size is not known either: that end can be another chunk's
    // (see the module docs).
    let units = layout.and_then(|layout| layout.units).filter(|units| {
        let first_unit = first_unit_len(units.clusters.size);
        chain.end > first_unit && (chain.last >= first_unit || chain.own_record)
    });
    let spread = if compressed && units.is_none() {
        let before = source_before(search, offset);
        compressed::spread_ways(&before, offset)
    } else {
        Vec::new()
    };
    let mut at = Break {
        offset,
        header,
        compressed,
        trial,
        joined,
        units,
        spread,
        chain,
        decoded: Vec::new(),
        lead: None,
        follow_tries: FOLLOW_TRIES,
        followed: false,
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
            // With the cluster size not known, the data is decoded as with 4 KiB clusters: of
            // a chunk with smaller clusters, that is its first unit alone.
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
        // A way at this break adds this piece to the chunk.
        for piece in 2..=MAX_FRAGMENTS {
            match self.look(search, &next_chunk_units, MAX_FRAGMENTS - piece) {
                Weight::Proven(units) => return self.finish(units),
                Weight::Spent => return None,
                Weight::Lead | Weight::Nothing => {}
            }
            let lead = self.lead.take()?;
            self.trial = self.go_on(lead).joined;
        }
        None
    }

    /// Goes on from `lead`: the chunk is as that way makes it, at its own break. Gives the chunk
    /// as it was.
    fn go_on(&mut self, lead: Lead) -> Before {
        let decoded = lead.units.zip(lead.decoded).into_iter().collect();
        let units = lead.units.or(self.units);
        Before {
            joined: std::mem::replace(&mut self.joined, lead.joined),
            units: std::mem::replace(&mut self.units, units),
            chain: std::mem::replace(&mut self.chain, lead.chain),
            decoded: std::mem::replace(&mut self.decoded, decoded),
            lead: (lead.units, lead.decoded),
            followed: std::mem::replace(&mut self.followed, lead.followed),
        }
    }

    /// Takes the chunk back to the break where it was `before`, with the lead that it went on
    /// from as its lead: one that was followed in vain.
    fn go_back(&mut self, before: Before) {
        let (units, decoded) = before.lead;
        self.lead = Some(Lead {
            joined: std::mem::replace(&mut self.joined, before.joined),
            units,
            chain: std::mem::replace(&mut self.chain, before.chain),
            decoded,
            followed: true,
        });
        self.units = before.units;
        self.decoded = before.decoded;
        self.followed = before.followed;
    }

    /// Goes on from the lead at this break, and then from the lead between units at each break
    /// after it, for up to `more` breaks: to the way that proves the chunk, when they lead to
    /// one. When they do not, or the [`FOLLOW_TRIES`] of the chunk run out first, the chunk is
    /// at this break as it was, with its lead, and the answer is [`Weight::Nothing`].
    ///
    /// The search can then go on from that same lead, when no other way at this break gives a
    /// better one. The lead between units at the next break is then one of those that were
    /// followed in vain, and so on: they are not followed again.
    fn follow_between_units<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        more: usize,
    ) -> Weight {
        if self.followed {
            if let Some(lead) = &mut self.lead {
                lead.followed = true;
            }
            return Weight::Nothing;
        }
        // The tries here are this step's own.
        let tries = std::mem::replace(&mut search.tries, self.follow_tries);
        let mut behind = Vec::new();
        let mut weight = Weight::Nothing;
        while behind.len() < more
            && matches!(weight, Weight::Lead | Weight::Nothing)
            && let Some(lead) = self.lead.take()
        {
            behind.push(self.go_on(lead));
            weight = self.weigh_between_units(search);
        }
        self.follow_tries = std::mem::replace(&mut search.tries, tries);
        if matches!(weight, Weight::Proven(_)) {
            return weight;
        }
        for before in behind.into_iter().rev() {
            self.go_back(before);
        }
        Weight::Nothing
    }

    /// Tries each way of going on with the chunk at this break: those the record after the
    /// break shows, then, for a compressed chunk, those that start at a unit further on. A way
    /// here adds a piece to the chunk, and up to `more` can follow it.
    fn look<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        next_chunk_units: &[u64],
        more: usize,
    ) -> Weight {
        let weight = if self.compressed {
            self.weigh_between_units(search)
        } else {
            let splices = self.raw_splices(search);
            self.weigh_all(search, splices)
        };
        if matches!(weight, Weight::Proven(_) | Weight::Spent) || !self.compressed {
            return weight;
        }
        // The ways below are many. When a way between units gives a lead here, the leads of
        // that kind alone are followed first: they take few tries (see the module docs).
        if let weight @ Weight::Proven(_) = self.follow_between_units(search, more) {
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
                if matches!(weight, Weight::Proven(_) | Weight::Spent) {
                    return weight;
                }
                if self.lead_end() != lead {
                    break;
                }
            }
        }
        Weight::Nothing
    }

    /// Weighs each way of going on with a compressed chunk after a break between units.
    fn weigh_between_units<R: Read + Seek>(&mut self, search: &mut Search<'_, R>) -> Weight {
        match self.between_units(search) {
            Some(splices) => self.weigh_all(search, splices),
            None => Weight::Spent,
        }
    }

    /// The ways that the units can follow each other, for one that starts at `unit` in the
    /// source: the one that is known, when the unit is at a cluster boundary of it, else each
    /// that has a cluster boundary there.
    fn ways(&self, unit: u64) -> impl Iterator<Item = Units> {
        let at_boundary = move |units: &Units| units.clusters.has_boundary_at(unit);
        let known = self.units.filter(at_boundary);
        let all = self.units.is_none().then(|| {
            let spread = self.spread.iter().copied().filter(at_boundary);
            Units::packed_at(unit).chain(spread)
        });
        known.into_iter().chain(all.into_iter().flatten())
    }

    fn lead_end(&self) -> Option<usize> {
        self.lead.as_ref().map(|lead| lead.chain.end)
    }

    /// Weighs each of `splices`, up to the first that proves the chunk.
    fn weigh_all<R: Read + Seek>(
        &mut self,
        search: &mut Search<'_, R>,
        splices: Vec<Splice>,
    ) -> Weight {
        let mut any = Weight::Nothing;
        for splice in splices {
            match self.weigh(search, splice) {
                weight @ (Weight::Proven(_) | Weight::Spent) => return weight,
                Weight::Lead => any = Weight::Lead,
                Weight::Nothing => {}
            }
        }
        any
    }

    /// Weighs the chunk that `splice` makes: proven, or a lead when its records follow each
    /// other past `splice.past`, further than the best lead so far.
    fn weigh<R: Read + Seek>(&mut self, search: &mut Search<'_, R>, splice: Splice) -> Weight {
        let cost = if self.compressed {
            EVTX_CHUNK_SIZE
        } else {
            self.joined.input.len()
        };
        // The data from where it is, with the units as they are, is the chunk as it is.
        if splice.units == self.units && self.joined.goes_on(splice.at, splice.from) {
            return Weight::Nothing;
        }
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
        if verdict.proven {
            return Weight::Proven(splice.units);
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
            followed: false,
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
                if from >= search.source_len {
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
            // Where the unit would start in the chunk, and the ways its units can be. The break
            // can be in the last record that holds up: what follows it can be another chunk of
            // the log, whose records have the same sizes at the same places.
            let min_at = self.chain.last.max(SUB_BLOCK_SIZE);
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
                        .filter(|&&unit| self.ways(unit).any(|way| starts_unit(way, unit_at)))
                        .map(|&unit| (unit, unit_at))
                        .take(MAX_PLACES - places.len()),
                );
                if places.len() == MAX_PLACES {
                    break;
                }
            }
            for (unit, unit_at) in places {
                let ways = self.ways(unit).filter(|&way| starts_unit(way, unit_at));
                for way in ways.collect::<Vec<_>>() {
                    // Where that unit starts in the data as it is, which goes on elsewhere
                    // there.
                    let decoded = self.decoded(search, way)?;
                    if let Some(next) = decoded.units().iter().find(|next| next.out == unit_at) {
                        splices.push(Splice {
                            at: next.start,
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
    /// are. Unless the chunk's next record starts where its records stop, the record that the
    /// break cut can be the last one that holds up (see the module docs).
    fn units_after_break<R: Read + Seek>(&self, search: &Search<'_, R>) -> Vec<u64> {
        let first = if self.chain.own_record {
            self.chain.next_id.saturating_add(1)
        } else {
            self.chain.next_id
        };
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
            if !places.contains(&unit) && self.ways(unit).next().is_some() {
                places.push(unit);
            }
        }
        places.sort_unstable();
        places
    }

    /// The ways of going on with the chunk up to the unit that starts at `anchor` in the source,
    /// which is `which` of the chunk's units. The break is in a unit that holds the record that
    /// it cut, at a cluster boundary, and the data after it is in the clusters before the
    /// anchor: the sub-blocks of the units from the break on must end where the anchor starts.
    /// `None` when the budget is spent.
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
        let chain = self.chain;
        // The first record that does not hold up ends before here, or its header does when that
        // does not give its size.
        let wrong_before = chain.end + chain.cut_size.unwrap_or(EVTX_RECORD_HEADER_SIZE);
        let ways: Vec<Units> = self.ways(anchor).collect();
        for way in ways {
            let size = way.clusters.unit_size();
            // The break is in the unit where the record cut by it starts, or in one that the
            // rest of that record would be in.
            let unit_of = |at: usize| (at + CHUNK_IN_UNIT) / size;
            let first = unit_of(chain.end);
            let last = unit_of(chain.end + chain.cut_size.unwrap_or(1) - 1);
            // Unless the chunk's next record starts where its records stop, the last record
            // that holds up can be cut too (see the module docs): the unit where it starts is
            // tried after the others.
            let before =
                Some(unit_of(chain.last)).filter(|&unit| unit < first && !chain.own_record);
            for broken in (first..=last).chain(before) {
                let anchor_unit = match which {
                    Anchor::AfterBreak => broken + 1,
                    Anchor::Last => EVTX_CHUNK_SIZE / size,
                };
                if anchor_unit <= broken || anchor_unit * size > EVTX_CHUNK_SIZE {
                    continue;
                }
                let decoded = self.decoded(search, way)?;
                let Some(unit) = decoded.units().get(broken) else {
                    continue;
                };
                let walk = Walk {
                    joined: &self.joined,
                    offset: self.offset,
                    units: way,
                    unit_in: unit.start,
                    // With the units known, the records were walked in what this way decodes.
                    // With the units not known, they were walked in what 4 KiB clusters decode,
                    // and a way that finds the units after the first can decode further.
                    wrong_within: self.units.map(|_| wrong_before.saturating_sub(unit.out)),
                    units_from: broken,
                    units_to: anchor_unit,
                    window: &self.window,
                    window_start,
                };
                walk.splices(
                    search,
                    anchor,
                    anchor_unit - broken,
                    chain.end,
                    &mut splices,
                );
            }
        }
        Some(splices)
    }

    /// The pieces of the proven trial: up to its free space for a raw
    /// chunk; for a compressed one, as many as its decode up to the end of the unit that holds
    /// its free space looks at.
    fn finish(&mut self, units: Option<Units>) -> Option<Stored> {
        let joined = &self.trial;
        let fso = self.header.free_space_offset as usize;
        if !self.compressed {
            return Stored::new(joined.extents(fso), None);
        }
        let units = units?;
        let mut layout = Layout::new(Some(units), unit_end(units.clusters, fso));
        let decoded = layout.decode(
            &joined.input,
            self.offset,
            &mut Prefix::default(),
            &mut self.chunk,
        );
        let compressed = Compressed {
            layout,
            data: decoded.data().collect(),
        };
        Stored::new(joined.extents(layout.read_len), Some(compressed))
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

/// The sub-blocks of a compressed chunk's units from one on, walked by their headers as
/// [`lznt1::decode_units`] walks them, with the data going on elsewhere from a break.
struct Walk<'w> {
    joined: &'w Joined,
    offset: u64,
    units: Units,
    /// Where the first unit walked starts in the data, and its number in the chunk.
    unit_in: usize,
    units_from: usize,
    /// How many bytes the first unit walked decodes to, as the data is, up to the end of the
    /// first record that does not hold up, when the records show that.
    wrong_within: Option<usize>,
    /// The number of the unit where the walk ends.
    units_to: usize,
    /// The source from `window_start`, which holds the data after the break.
    window: &'w [u8],
    window_start: u64,
}

impl Walk<'_> {
    /// Each break at a cluster boundary of the first unit walked that can make the chunk, with
    /// the data after it in the clusters right before `anchor`, where the walk ends: at most
    /// `units` units' worth of them. Of the breaks that make the same chunk, the first one.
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
        let (last_break, alike_from) = self.limits();
        let last_break = last_break.min(self.unit_in + size);
        let breaks = (first_break - self.offset..)
            .step_by(cluster)
            .map(|at| at as usize)
            .take_while(|&at| at <= last_break && at <= self.joined.input.len());
        for at in breaks {
            let found = splices.len();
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
            // From `alike_from` on, each break makes the same chunk as this one.
            if at >= alike_from && splices.len() > found {
                break;
            }
        }
    }

    /// What the first unit walked shows, as the data is, of the breaks in it: the last place
    /// where one can make the chunk, and the place from which each makes the same chunk as the
    /// one before it. A break past the headers that tell how the unit is stored leaves it
    /// stored as it is now.
    fn limits(&self) -> (usize, usize) {
        let input = &self.joined.input;
        let header = |at: usize| lznt1::header_at(input, at);
        let shape = self.shape(header, input.len(), self.unit_in, self.units_from);
        match (shape.kind, self.wrong_within) {
            // Sub-blocks: after such a break the unit decodes to what it decodes to now. Of
            // units that are 16 clusters apart, the next one starts at the same place, too.
            (UnitKind::Compressed | UnitKind::Ended, _) if self.units.is_spread() => {
                (usize::MAX, shape.looked)
            }
            // Stored as it is: the bytes before such a break are the chunk's as they are. With
            // a record that does not hold up among them, the break does not make the chunk.
            (UnitKind::Stored, Some(wrong)) => {
                let wrong_from = shape.looked.max(self.unit_in + wrong);
                (wrong_from.saturating_sub(1), usize::MAX)
            }
            _ => (usize::MAX, usize::MAX),
        }
    }

    /// The shape of unit `unit` of the chunk, which starts at `at` in data of `data_len` bytes
    /// that `header` reads.
    fn shape(
        &self,
        header: impl Fn(usize) -> Option<u16>,
        data_len: usize,
        at: usize,
        unit: usize,
    ) -> UnitShape {
        let clusters = self.units.clusters;
        let first = unit == 0;
        let wanted = if first {
            first_unit_len(clusters.size)
        } else {
            clusters.unit_size()
        };
        lznt1::unit_shape(header, data_len, at, clusters, wanted, first)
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
        let mut at = self.unit_in;
        for unit in self.units_from..self.units_to {
            let unit_start = at;
            let shape = self.shape(header, data_len, at, unit);
            let compressed = match shape.kind {
                UnitKind::Compressed | UnitKind::Ended => {
                    at = shape.end;
                    true
                }
                // A unit after the first whose headers do not hold up is stored as it is.
                UnitKind::Stored if unit != 0 => {
                    at += self.units.clusters.unit_size();
                    false
                }
                _ => return None,
            };
            (at, _) = self
                .units
                .next_unit(self.offset, unit_start, at, compressed, header);
        }
        Some(at)
    }
}

/// Where the compression unit that the compressed chunk whose data starts at `next_chunk`
/// starts in may start (see [`compressed::first_unit_starts`]).
fn unit_before<R: Read + Seek>(search: &mut Search<'_, R>, next_chunk: u64) -> Vec<u64> {
    let before = source_before(search, next_chunk);
    compressed::first_unit_starts(&before, next_chunk)
        .map(|before| next_chunk - u64::from(before))
        .collect()
}

/// The source before the compressed chunk whose data starts at `offset`: as much as its first
/// compression unit can start before it.
fn source_before<R: Read + Seek>(search: &mut Search<'_, R>, offset: u64) -> Vec<u8> {
    let start = offset.saturating_sub(compressed::BEFORE_CHUNK as u64);
    let mut before = vec![0u8; (offset - start) as usize];
    search.read(start, &mut before);
    before
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evtx_parser::EVTX_FILE_HEADER_SIZE;
    use std::io::Cursor;

    /// A search of `source` that found nothing to go on with, and has nothing left to spend.
    fn spent_search(source: &mut Cursor<Vec<u8>>) -> Search<'_, Cursor<Vec<u8>>> {
        let source_len = source.get_ref().len() as u64;
        Search {
            source,
            source_len,
            budget: 0,
            tries: 0,
            limited: false,
            copies_looked: 0,
            units: Index::default(),
            lone: Index::default(),
            next_chunks: Index::default(),
            scratch: Scratch::default(),
        }
    }

    /// The header of the first chunk of a sample log.
    fn chunk_header() -> EvtxChunkHeader {
        let log = include_bytes!("../../samples/security.evtx");
        EvtxChunkHeader::from_bytes(&log[EVTX_FILE_HEADER_SIZE..]).unwrap()
    }

    /// A cut compressed chunk at a break, with `lead` there. Its data is `[1; 64]` from offset
    /// 512, decoded as with the cluster size not known.
    fn at_a_break(header: &EvtxChunkHeader, lead: Lead) -> Break<'_> {
        let mut chunk = vec![0; EVTX_CHUNK_SIZE];
        let joined = Joined {
            pieces: vec![Piece { at: 0, from: 512 }],
            input: vec![1; 64],
        };
        let way = Units::FIRST_UNIT;
        let decoded = decode(&joined.input, 512, way, &mut chunk);
        Break {
            offset: 512,
            header,
            compressed: true,
            joined,
            units: None,
            spread: Vec::new(),
            chain: AT_THE_BREAK,
            decoded: vec![(way, decoded)],
            lead: Some(lead),
            follow_tries: FOLLOW_TRIES,
            followed: false,
            trial: Joined::default(),
            chunk,
            window: Vec::new(),
        }
    }

    /// The records of the chunk of [`at_a_break`].
    const AT_THE_BREAK: Chain = Chain {
        last: 4000,
        end: 4400,
        next_id: 4,
        cut_size: Some(400),
        own_record: true,
    };

    /// A way of going on from [`at_a_break`]: `[2; 64]`, with a second piece.
    fn led() -> Joined {
        Joined {
            pieces: vec![Piece { at: 0, from: 512 }, Piece { at: 32, from: 2048 }],
            input: vec![2; 64],
        }
    }

    /// That the chunk is as [`at_a_break`] made it, with `chain` and `decoded` for a lead that
    /// is [`led`] with `units`, and that was followed in vain.
    fn assert_back_at_the_break(
        at: &Break<'_>,
        units: Units,
        chain: Chain,
        decoded: Option<Decoded>,
    ) {
        assert_eq!(at.joined.extents(64), [512..576]);
        assert_eq!(at.joined.input, [1; 64]);
        assert_eq!((at.units, at.chain), (None, AT_THE_BREAK));
        assert!(!at.followed);
        let way = Units::FIRST_UNIT;
        let first = decode(&at.joined.input, 512, way, &mut vec![0; EVTX_CHUNK_SIZE]);
        assert_eq!(at.decoded, [(way, first)]);
        let lead = at.lead.as_ref().unwrap();
        assert_eq!(lead.joined.extents(64), [512..544, 2048..2080]);
        assert_eq!(lead.joined.input, [2; 64]);
        assert_eq!((lead.units, lead.chain), (Some(units), chain));
        assert_eq!(lead.decoded, decoded);
        assert!(lead.followed);
    }

    #[test]
    fn leads_followed_in_vain_leave_the_chunk_at_its_break_with_its_lead() {
        let header = chunk_header();
        let mut source = Cursor::new(vec![0; 256]);
        let mut search = spent_search(&mut source);
        // No unit goes on with the lead.
        let units = Units::packed_at(0).nth(1).unwrap();
        let chain = Chain {
            last: 9000,
            end: 9400,
            next_id: header.first_event_record_id + 9,
            cut_size: None,
            own_record: false,
        };
        let decoded = decode(&led().input, 512, units, &mut vec![0; EVTX_CHUNK_SIZE]);
        let mut at = at_a_break(
            &header,
            Lead {
                joined: led(),
                units: Some(units),
                chain,
                decoded: Some(decoded),
                followed: false,
            },
        );
        assert_eq!(at.follow_between_units(&mut search, 1), Weight::Nothing);
        assert_back_at_the_break(&at, units, chain, Some(decoded));
    }

    /// A lead whose break is 112 bytes into a unit of the chunk, before a record.
    fn lead_before_a_record(header: &EvtxChunkHeader) -> Lead {
        let unit_at = 2 * SMALLEST_UNIT - CHUNK_IN_UNIT;
        Lead {
            joined: led(),
            units: Units::packed_at(0).find(|&units| starts_unit(units, unit_at)),
            chain: Chain {
                last: unit_at - 300,
                end: unit_at + 112,
                next_id: header.first_event_record_id + 9,
                cut_size: None,
                own_record: false,
            },
            decoded: None,
            followed: false,
        }
    }

    /// A search with tries and budget to spend, where a unit of the source holds the record
    /// after the break of [`lead_before_a_record`]. To see where that unit starts in the chunk's
    /// data, going on from the lead takes one try, which decodes the chunk as the lead has it.
    /// The data has no unit there.
    fn search_with_a_unit<'s>(
        source: &'s mut Cursor<Vec<u8>>,
        header: &EvtxChunkHeader,
    ) -> Search<'s, Cursor<Vec<u8>>> {
        let mut search = spent_search(source);
        search.budget = 8 * EVTX_CHUNK_SIZE as u64;
        search.tries = 5;
        let record = lead_before_a_record(header).chain.next_id;
        search.units = Index::new(vec![((record, 112), 4096)]);
        search
    }

    #[test]
    fn following_leads_takes_none_of_the_tries_of_the_other_ways() {
        let header = chunk_header();
        let mut source = Cursor::new(vec![0; 256]);
        let mut search = search_with_a_unit(&mut source, &header);
        let lead = lead_before_a_record(&header);
        let (units, chain) = (lead.units.unwrap(), lead.chain);
        let mut at = at_a_break(&header, lead);
        at.follow_tries = 1;
        assert_eq!(at.follow_between_units(&mut search, 2), Weight::Nothing);
        assert_eq!(
            (at.follow_tries, search.tries, search.limited),
            (0, 5, false)
        );
        assert_back_at_the_break(&at, units, chain, None);
        // With none left, the search goes on with the other ways, and notes the limit.
        assert_eq!(at.follow_between_units(&mut search, 2), Weight::Nothing);
        assert_eq!(
            (at.follow_tries, search.tries, search.limited),
            (0, 5, true)
        );
        assert_back_at_the_break(&at, units, chain, None);
    }

    #[test]
    fn leads_followed_in_vain_are_not_followed_again_from_the_breaks_after() {
        let header = chunk_header();
        let mut source = Cursor::new(vec![0; 256]);
        let mut search = search_with_a_unit(&mut source, &header);
        let mut at = at_a_break(&header, lead_before_a_record(&header));
        assert_eq!(at.follow_between_units(&mut search, 2), Weight::Nothing);
        assert_eq!(at.follow_tries, FOLLOW_TRIES - 1);
        // The search goes on from that lead, as `run` does when no other way at the break gave
        // a better one, and finds the next lead between units: one of those followed before.
        let lead = at.lead.take().unwrap();
        at.go_on(lead);
        at.lead = Some(lead_before_a_record(&header));
        assert_eq!(at.follow_between_units(&mut search, 1), Weight::Nothing);
        assert_eq!((at.follow_tries, search.limited), (FOLLOW_TRIES - 1, false));
        assert_eq!(at.joined.input, [2; 64]);
        // And so from the break after that one.
        let lead = at.lead.take().unwrap();
        at.go_on(lead);
        at.lead = Some(lead_before_a_record(&header));
        assert_eq!(at.follow_between_units(&mut search, 1), Weight::Nothing);
        assert_eq!(at.follow_tries, FOLLOW_TRIES - 1);
        // A lead that another way gave was not followed: the leads after it are.
        at.go_on(lead_before_a_record(&header));
        at.lead = Some(lead_before_a_record(&header));
        assert_eq!(at.follow_between_units(&mut search, 1), Weight::Nothing);
        assert_eq!(at.follow_tries, FOLLOW_TRIES - 2);
    }

    #[test]
    fn a_splice_where_the_last_piece_goes_on_in_the_source_adds_no_piece() {
        let mut source = Cursor::new((0..=255).collect::<Vec<u8>>());
        let mut search = spent_search(&mut source);
        let joined = Joined {
            pieces: vec![Piece { at: 0, from: 16 }],
            input: (16..80).collect(),
        };
        let mut out = Joined::default();
        // As a way of going on with a compressed chunk does, when it takes the data from where
        // it is with other units.
        joined.splice_into(&mut search, 32, 48, &mut out);
        assert_eq!(out.extents(64), [16..80]);
        assert_eq!(out.input, joined.input);
        joined.splice_into(&mut search, 32, 128, &mut out);
        assert_eq!(out.extents(64), [16..48, 128..160]);
        assert_eq!(out.input[32..], (128..160).collect::<Vec<u8>>());
        assert!(out.goes_on(40, 136));
        assert!(!out.goes_on(40, 137));
        // Before the last piece, the data from there on is not all from one place.
        assert!(!out.goes_on(24, 40));
    }
}
