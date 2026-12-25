//! Chunks of logs that NTFS compressed.
//!
//! NTFS compresses a file in compression units of 16 clusters, with LZNT1 (see [`lznt1`]). An
//! EVTX file has a 4 KiB header and then 64 KiB chunks, so each chunk starts 4 KiB into a
//! compression unit, at the start of its second LZNT1 sub-block, whatever the cluster size. The
//! first bytes that a sub-block decodes to are literals, so the chunk's magic is in the source
//! as it is: 3 bytes after the start of the sub-block (its header and a flag byte of zero) when
//! the sub-block is compressed, or 2 when it is stored as it is.
//!
//! With 4 KiB clusters, a compression unit is 64 KiB, and a chunk is the last 15 sub-blocks of
//! one unit and the first of the next. With 512-byte clusters a unit is 8 KiB, and a chunk is
//! in 9 of them. Neither the cluster size nor where the clusters start in the source is known,
//! so each of the 15 ways (see [`Clusters::all`]) is tried until the chunk's events CRC32
//! matches. The way that worked last is tried first.
//!
//! # How chunks are decoded and chosen
//!
//! The units of a file that is not fragmented follow each other on disk in one of two ways (see
//! [`lznt1::Spacing`]). Each cluster size, with each place the clusters can start at in the
//! source (at a 512-byte sector), is tried with each until the chunk's events CRC32 matches.
//!
//! - With each unit right after the one before, a unit whose data ends on a cluster boundary is
//!   followed by two zeros there when ntfs-3g wrote it, and maybe not when Windows did: when
//!   such zeros are met, both readings are tried.
//! - With the units 16 clusters apart, the chunk's first unit starts where the sub-block that
//!   ends at the chunk's data begins, at a sector: without that sub-block (it is overwritten, or
//!   can't be read), this way is not tried. The bytes between the units are not the chunk's:
//!   they are searched as the rest of the source is.
//! - A chunk whose records end in the first compression unit of more than one cluster size,
//!   which decode them the same (in its first 4 KiB with any), keeps only what they all decode,
//!   and its cluster size is not known (see `NtfsCompression::cluster_size`).
//! - When the events CRC32 does not match, the records after the first unit count only when
//!   they are shown to be the chunk's (see [`Score::of`]): what is where a way puts the second
//!   unit can be another file's, and a record of another log there can have an ID that this
//!   chunk's header expects. Else the chunk is kept as one whose records end in its first unit.
//! - The bytes before a raw chunk can look like the start of a sub-block by chance. Of the chunk
//!   decoded and the chunk as it is, the one whose events CRC32 matches is kept, then the one
//!   with more bytes of whole records (a record is whole with its magic, its size at both ends
//!   and an ID in the chunk's range). The first 4 KiB are the same both ways, a sub-block
//!   stored as it is, and the raw chunk's records after them count only when they are shown to
//!   be the chunk's, as above: after a compressed chunk whose first sub-block is stored, they
//!   are another log's. When neither is ahead, the raw one is kept if it has such records, and
//!   else the decoded one: LZNT1 data follows those 4 KiB.
//! - Once a chunk's events CRC32 matches, the chunk magics in the data it was decoded from are
//!   not looked at: they are its data.
//! - The source bytes that a compressed chunk decodes from are not searched for lone records:
//!   the records of a decoded chunk are the chunk's. A decoded chunk is a source of templates
//!   for lone records as a raw one is, read from it decoded.
//! - A crafted source could have a chunk header that holds up every few hundred bytes, each
//!   decoded in 30 ways and more. What all chunks decode to is limited to 64 MiB, and 32 bytes for
//!   each byte of the source, so that the time a carve takes grows with the source and no
//!   faster. A volume of compressed logs takes about 2 bytes for each of its own; past the
//!   limit, a chunk keeps only its first 4 KiB.
//!
//! What is not handled:
//!
//! - A chunk whose file is fragmented where the chunk is: its units do not follow each other.
//!   It keeps its records up to the fragment's end, unless the rest is found (see
//!   the `fragments` module).
//! - A chunk whose events CRC32 does not match with any cluster size (it is damaged, or was
//!   being written) keeps the part up to the last of its records that is whole (its magic, its
//!   size at both ends, an ID in the chunk's range) and shown to be its own, without its slack.
//! - A log whose 4 KiB file header is not where an EVTX file has it, so that its chunks do not
//!   start 4 KiB into a compression unit.
//! - A chunk whose first 4 KiB were stored as they are, because they did not compress, and its
//!   unit with them: then there is no LZNT1 data before the magic, and the chunk is carved as a
//!   raw chunk, whose bytes after its first unit are not its own.
//! - Lone records in compressed data. They are looked for in the source as it is, so the
//!   records of a compressed chunk that could not be decoded, or of the part of one past what
//!   was kept, are not found, unless NTFS stored their compression unit as it is.

use std::ops::{Range, RangeInclusive};

use super::lznt1::{
    self, Clusters, MAX_SUB_BLOCK_LEN, Prefix, SUB_BLOCK_SIZE, Spacing, UnitData, Units,
};
use super::{CHUNK_HEAD_SIZE, SECTOR, looks_like_a_chunk};
use crate::evtx_chunk::{EVTX_CHUNK_HEADER_SIZE, EvtxChunkHeader, events_crc_matches};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{EVTX_RECORD_MAGIC, whole_record_end};
use crate::utils::bytes;

/// Where in its compression unit a chunk starts: after the 4 KiB file header.
pub(super) const CHUNK_IN_UNIT: usize = 4096;
/// How many bytes of the source decoding a chunk looks at, at most, from the start of its first
/// sub-block (see [`max_input_len`]).
pub(super) const MAX_INPUT_LEN: usize = max_input_len();

/// The most that decoding a chunk looks at with any cluster size. Of its first compression unit,
/// the sub-blocks after the file header's, an end marker and less than a cluster up to the next
/// unit. Of each unit after that, 16 clusters at most: a compressed unit takes at most 15 and
/// its end marker, and one stored as it is takes 16. Of the last, which the chunk may hold only
/// part of, as many sub-blocks as that part, or that part stored as it is. Then a sub-block in
/// which decoding stops, which it looks at all of. Units that are 16 clusters apart take less:
/// of the first, what is left of its 16 clusters after the file header's sub-block, then 16
/// clusters of each, and of the last as above.
const fn max_input_len() -> usize {
    let mut most = 0;
    let mut i = 0;
    while i < lznt1::CLUSTER_SIZES.len() {
        let cluster = lznt1::CLUSTER_SIZES[i] as usize;
        let unit = cluster * lznt1::CLUSTERS_PER_UNIT;
        let mut decoded = unit - CHUNK_IN_UNIT;
        let mut len = decoded / SUB_BLOCK_SIZE * MAX_SUB_BLOCK_LEN + 2 + cluster - 1;
        while decoded < EVTX_CHUNK_SIZE {
            let wanted = if unit < EVTX_CHUNK_SIZE - decoded {
                unit
            } else {
                EVTX_CHUNK_SIZE - decoded
            };
            let compressed = wanted.div_ceil(SUB_BLOCK_SIZE) * MAX_SUB_BLOCK_LEN;
            len += if wanted == unit || wanted > compressed {
                wanted
            } else {
                compressed
            };
            decoded += wanted;
        }
        len += MAX_SUB_BLOCK_LEN;
        if len > most {
            most = len;
        }
        i += 1;
    }
    most
}

/// How a chunk found in NTFS-compressed data decodes from the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    /// How its compression units follow each other. `None` when only sub-blocks of the chunk's
    /// first compression unit are decoded, as many as every cluster size that could be right
    /// has there: they decode the same with any of them.
    pub(super) units: Option<Units>,
    /// How many bytes of the chunk are decoded.
    pub(super) decoded_len: usize,
    /// How many bytes of the source the units decoded take, from the chunk's offset.
    pub(super) input_len: usize,
    /// Which of them are the data of a unit: the others are between two units.
    pub(super) data: UnitData,
    /// How many bytes of the source decoding looks at, from the chunk's offset: decoding them
    /// again gives the same chunk.
    pub(super) read_len: usize,
}

impl Layout {
    pub(super) fn new(units: Option<Units>, decoded_len: usize) -> Layout {
        Layout {
            units,
            decoded_len,
            input_len: 0,
            data: UnitData::default(),
            read_len: 0,
        }
    }

    /// Decodes the chunk from `input`, which starts at `start` in the source, into `chunk`,
    /// and fills the rest of it with zeros. Sets how much of `input` that takes and looks at.
    /// This is how a chunk is decoded both when it is found and when it is read, so the two
    /// agree. `prefix` is as for [`lznt1::decode_units`].
    pub(super) fn decode(
        &mut self,
        input: &[u8],
        start: u64,
        prefix: &mut Prefix,
        chunk: &mut [u8],
    ) -> lznt1::Decoded {
        // Without units, only the first sub-block is wanted, which is all of the first unit
        // with any clusters.
        let units = self.units.unwrap_or(Units::FIRST_UNIT);
        let decoded = lznt1::decode_units(
            input,
            start,
            units,
            CHUNK_IN_UNIT,
            prefix,
            &mut chunk[..self.decoded_len],
        );
        chunk[decoded.len..].fill(0);
        self.input_len = decoded.input_len;
        self.data = decoded.data();
        self.read_len = decoded.read_len;
        decoded
    }

    /// Which bytes of the source from the chunk's offset are between its compression units, when
    /// they are 16 clusters apart: they are not the chunk's.
    pub(super) fn gaps(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let spread = self.units.is_some_and(|units| units.is_spread());
        self.data.gaps().take(if spread { usize::MAX } else { 0 })
    }

    /// The layout of the chunk's first 4 KiB: its first sub-block, which decodes alone.
    pub(super) fn first_sub_block(self) -> Layout {
        Layout {
            decoded_len: self.decoded_len.min(SUB_BLOCK_SIZE),
            read_len: self.read_len.min(MAX_SUB_BLOCK_LEN),
            ..self
        }
    }
}

/// How many bytes before a chunk magic [`sub_block_before`] looks at, at most.
pub(super) const BEFORE_MAGIC: usize = 3;

/// How far before a chunk magic the LZNT1 sub-block that holds it starts, if the (up to
/// [`BEFORE_MAGIC`]) bytes `before` it are the start of one. Only these magics are decoded: the
/// test costs nothing next to the search.
pub(super) fn sub_block_before(before: &[u8]) -> Option<usize> {
    match before {
        // A compressed sub-block with a flag byte of 8 literals.
        [_, high, 0] if high & 0xF0 == 0xB0 => Some(3),
        // A sub-block stored as it is.
        [.., low, high] if u16::from_le_bytes([*low, *high]) == lznt1::STORED_HEADER => Some(2),
        _ => None,
    }
}

/// How many bytes of the source before a chunk's data are looked at for the start of its first
/// compression unit, at most: the sub-block that holds the 4 KiB of the file before the chunk.
pub(super) const BEFORE_CHUNK: usize = MAX_SUB_BLOCK_LEN;

/// Where the compression unit that a chunk starts in may start, for a chunk whose data is at
/// `start` in the source and whose data `before` comes before: how many bytes before `start`
/// the sectors are whose sub-block ends there, as its header says. Almost always one, as only
/// one in thousands of sectors that hold other data starts with such a header.
pub(super) fn first_unit_starts(before: &[u8], start: u64) -> impl Iterator<Item = u32> {
    let window = &before[before.len().saturating_sub(BEFORE_CHUNK)..];
    let window_start = start - window.len() as u64;
    let first = (window_start.next_multiple_of(SECTOR as u64) - window_start) as usize;
    (first..window.len()).step_by(SECTOR).filter_map(|at| {
        let len = window.len() - at;
        (lznt1::sub_block_len(&window[at..]) == Some(len)).then_some(len as u32)
    })
}

/// Whether `bytes` start as a compression unit stored compressed could: with the header of a
/// sub-block, whose first token is a literal when it is compressed, and after that sub-block
/// the header of another or the header of zero that ends the unit. Reads at most 4100 bytes.
/// A chunk split across fragments of its file goes on at such a place (see
/// [`super::fragments`]).
pub(super) fn unit_start(bytes: &[u8]) -> bool {
    let (Some(&low), Some(&high)) = (bytes.first(), bytes.get(1)) else {
        return false;
    };
    let Some(header) = lznt1::parse_header(u16::from_le_bytes([low, high])) else {
        return false;
    };
    match header.encoding {
        lznt1::Encoding::Compressed if bytes.get(2).is_none_or(|flags| flags & 1 != 0) => {
            return false;
        }
        lznt1::Encoding::Stored if header.payload_len != SUB_BLOCK_SIZE => return false,
        _ => {}
    }
    let len = header.payload_len;
    match bytes.get(2 + len..4 + len) {
        Some(&[0, 0]) => true,
        Some(&[low, high]) => lznt1::parse_header(u16::from_le_bytes([low, high])).is_some(),
        _ => false,
    }
}

/// How well bytes hold up as the chunk that their header describes: its events CRC32 matches,
/// or else how many bytes of whole records they hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Score {
    Records(usize),
    Crc32,
}

impl Score {
    /// How well `chunk` holds up as the chunk of `header`, and where the records that show it
    /// end: all of them when the events CRC32 matches. Else the whole records count.
    ///
    /// `first_unit` is how much of the chunk its first compression unit holds, with the
    /// clusters that it was decoded with. The sub-blocks of that unit follow each other in the
    /// source, so its records count as they are. The next unit was read from where those
    /// clusters put it, and what is there can be another file's: a unit stored as it is has no
    /// header to tell by, and a record of another log is whole there too when its ID is one
    /// that this chunk's header expects. So the records after the first unit count only when
    /// the chunk itself shows that its units are there:
    ///
    /// - its last record is where its header says, after the first unit (see
    ///   [`last_record_is_past`]), or
    /// - its records lead into the second unit (see [`records_lead_past`]). A log that was
    ///   damaged before it was compressed can have no whole record at the end of its first
    ///   unit, and then the last record still tells.
    ///
    /// For the chunk as it is in the source, `first_unit` is how much of it needs no showing
    /// (see `Reading::score` in the parent module).
    pub(super) fn of(chunk: &[u8], header: &EvtxChunkHeader, first_unit: usize) -> (Score, usize) {
        if events_crc_matches(chunk, header) {
            return (Score::Crc32, header.free_space_offset as usize);
        }
        let live_end = (header.free_space_offset as usize).min(chunk.len());
        let past = live_end > first_unit
            && (last_record_is_past(chunk, header, first_unit)
                || records_lead_past(chunk, header, first_unit));
        // Unless the records lead on, those that count start in the first unit.
        let starts_end = if past { live_end } else { first_unit };
        let ids = header.first_event_record_id..=header.last_event_record_id;
        let (bytes, end) = records_with(chunk, starts_end, live_end, ids)
            .fold((0, EVTX_CHUNK_HEADER_SIZE), |(bytes, _), record| {
                (bytes + record.len(), record.end)
            });
        (Score::Records(bytes), end)
    }
}

/// A chunk decoded from NTFS-compressed data by [`decode_chunk`].
pub(super) struct DecodedChunk {
    pub(super) header: EvtxChunkHeader,
    /// How much of the chunk to keep.
    pub(super) held: usize,
    /// How it decodes.
    pub(super) layout: Layout,
    /// Whether its events CRC32 matches.
    pub(super) crc32_matches: bool,
    /// How many bytes of the source are the chunk's data: the compression units that `layout`
    /// decodes. What follows them can be another file's: no record shows that it is the
    /// chunk's. When the records show no way that the units follow each other, its first unit,
    /// as the way that holds up best reads it, which can be more than `layout` decodes. A magic
    /// in them is the chunk's own data, but for those in [`Layout::gaps`].
    pub(super) data_len: usize,
}

/// The clusters of the last compressed chunk whose events CRC32 matched, and whether its units
/// were 16 clusters apart: the next chunk is most often of the same volume, or the same log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Preferred {
    clusters: Clusters,
    spread: bool,
}

/// A way that a chunk's compression units can follow each other, and how well the chunk holds
/// up decoded that way.
#[derive(Clone, Copy)]
struct Candidate {
    score: Score,
    /// Where the records that show this way end (see [`Score::of`]).
    verified_to: usize,
    units: Units,
    /// How many bytes of the source its first unit takes.
    first_unit_input_len: usize,
}

/// The ways that the units of the chunk whose data starts at `start` in the source, after the
/// data `before`, can be 16 clusters apart: with each place where its first unit may start, each
/// cluster size with the clusters at a boundary there.
pub(super) fn spread_ways(before: &[u8], start: u64) -> Vec<Units> {
    first_unit_starts(before, start)
        .flat_map(|before| {
            let unit = start - u64::from(before);
            Clusters::all_at(unit).map(move |clusters| Units {
                clusters,
                spacing: Spacing::Spread { before },
            })
        })
        .collect()
}

/// The ways to decode the chunk whose data starts at `start` in the source, after the data
/// `before`: `preferred` first. The two ways of a cluster size with the units right after each
/// other come one after the other, as [`Units::packed`] gives them: [`decode_chunk`] skips the
/// second when the first met no end marker that could be read both ways.
fn ways(before: &[u8], start: u64, preferred: Option<Preferred>) -> impl Iterator<Item = Units> {
    let spread = spread_ways(before, start);
    let last = preferred.map(|preferred| preferred.clusters);
    last.into_iter()
        .chain(Clusters::all().filter(move |&clusters| Some(clusters) != last))
        .flat_map(move |clusters| {
            let mut ways = Units::packed(clusters).to_vec();
            let at = match preferred {
                Some(Preferred { spread: true, .. }) => 0,
                _ => ways.len(),
            };
            let spread = spread.iter().filter(|units| units.clusters == clusters);
            ways.splice(at..at, spread.copied());
            ways
        })
}

/// Decodes the chunk whose first sub-block starts at `input[0]`, at `start` in the source,
/// into `chunk`, if it is one. `before` is the source before it: its last [`BEFORE_CHUNK`]
/// bytes are looked at. Tries `preferred` first, and sets it to what worked when the chunk's
/// events CRC32 shows that it did. Each way tried takes what it decodes from `budget`: when that
/// runs out, no more ways are tried.
///
/// Gives the chunk, and how much of it to keep: the part that the chunk's records show to be
/// decoded right. When the events CRC32 matches, that is up to the end of the compression unit
/// that holds the end of the records, with the slack after them in that unit. When it does not
/// (the chunk is damaged, or its file is fragmented, or it was being written), it is up to the
/// end of the unit that holds the end of the last whole record, less a record cut short there.
/// The rest is zeros: decoded with the wrong clusters, or from where a fragmented file goes on
/// elsewhere, it would be another chunk's data, or another file's.
///
/// Records that end within the first compression unit of more than one cluster size decode the
/// same with each of them, so they do not tell which is right: then only what all of them
/// decode is kept, and the cluster size is not known. So it is when no way could be tried, for
/// want of `budget`, or none shows records past the first sub-block: then only that is kept.
pub(super) fn decode_chunk(
    before: &[u8],
    input: &[u8],
    start: u64,
    preferred: &mut Option<Preferred>,
    budget: &mut u64,
    chunk: &mut [u8],
) -> Option<DecodedChunk> {
    // The chunk header is in the first sub-block. Most magics with what looks like the start of
    // a sub-block before them are not a chunk's, and its header tells.
    let first = chunk.first_chunk_mut::<SUB_BLOCK_SIZE>()?;
    lznt1::decode_sub_block_start(input, first, CHUNK_HEAD_SIZE).ok()?;
    let header = looks_like_a_chunk(&chunk[..CHUNK_HEAD_SIZE])?;
    let records_end = header.free_space_offset as usize;

    let mut prefix = Prefix::default();
    let mut best: Option<Candidate> = None;
    // How what is in `chunk` was decoded, and its length.
    let mut last: Option<(Layout, usize)> = None;
    if records_end > SUB_BLOCK_SIZE {
        // Whether the last way tried met zeros that could be an end marker or a unit's start.
        let mut ambiguous = false;
        for units in ways(before, start, *preferred) {
            let other_marker = units.spacing
                == Spacing::Packed {
                    marker_on_boundary: false,
                };
            if other_marker && !ambiguous {
                // It decodes the same as the way before.
                continue;
            }
            let decoded_len = unit_end(units.clusters, records_end);
            if *budget < decoded_len as u64 {
                log::debug!(
                    "carving: chunk in NTFS-compressed data at offset {start}: no more ways \
                     tried, the source has had its share of decoding"
                );
                break;
            }
            let mut layout = Layout::new(Some(units), decoded_len);
            let decoded = layout.decode(input, start, &mut prefix, chunk);
            ambiguous = decoded.ambiguous;
            *budget = budget.saturating_sub(decoded.work as u64);
            last = Some((layout, decoded.len));
            let records = &chunk[..decoded.len];
            let first_unit = first_unit_len(units.clusters.size);
            let (score, verified_to) = Score::of(records, &header, first_unit);
            if best.is_none_or(|best| score > best.score) {
                best = Some(Candidate {
                    score,
                    verified_to,
                    units,
                    first_unit_input_len: decoded.first_unit_input_len,
                });
            }
            if score == Score::Crc32 {
                break;
            }
        }
    }
    // Records past the first compression unit show which clusters are right. Records within
    // it decode the same with every cluster size whose first unit holds them: a larger unit
    // ends at the smaller one's end marker, with zeros after it. Then only what all of them
    // decode is kept, and of the source only that unit is shown to be the chunk's.
    let layout = match best {
        Some(best) if best.verified_to > first_unit_len(best.units.clusters.size) => {
            log::debug!(
                "carving: chunk in NTFS-compressed data at offset {start}: {:?}, records \
                 verified to {} of {records_end}",
                best.units,
                best.verified_to
            );
            if best.score == Score::Crc32 {
                *preferred = Some(Preferred {
                    clusters: best.units.clusters,
                    spread: best.units.is_spread(),
                });
            }
            Layout::new(
                Some(best.units),
                unit_end(best.units.clusters, best.verified_to),
            )
        }
        best => {
            let verified_to = best.map_or(0, |best| best.verified_to);
            let shortest = lznt1::CLUSTER_SIZES
                .iter()
                .map(|&size| first_unit_len(size))
                .filter(|&len| len >= verified_to)
                .min()
                .unwrap_or(SUB_BLOCK_SIZE);
            Layout::new(None, shortest)
        }
    };
    let (layout, len) = match last {
        Some((last, len))
            if (last.units, last.decoded_len) == (layout.units, layout.decoded_len) =>
        {
            (last, len)
        }
        _ => {
            let mut layout = layout;
            let len = layout.decode(input, start, &mut prefix, chunk).len;
            (layout, len)
        }
    };
    let records = &chunk[..len];
    if records.len() < CHUNK_HEAD_SIZE {
        return None;
    }
    let crc32_matches = events_crc_matches(records, &header);
    let held = if crc32_matches {
        len
    } else {
        let verified_to = whole_records(records, &header)
            .last()
            .map_or(EVTX_CHUNK_HEADER_SIZE, |record| record.end);
        before_cut_record(records, verified_to)
    };
    let data_len = match (layout.units, best) {
        // The first unit as the way that holds up best reads it: of ways that hold up alike,
        // the one tried first, which is the most likely.
        (None, Some(best)) => layout.input_len.max(best.first_unit_input_len),
        _ => layout.input_len,
    };
    Some(DecodedChunk {
        header,
        held,
        layout,
        crc32_matches,
        data_len,
    })
}

/// Whether the chunk's last record is where its header says, after the first compression
/// unit, which holds `first_unit` bytes of the chunk: whole, with the last ID of the header.
/// Another log's record is not at that very place with that very ID.
fn last_record_is_past(chunk: &[u8], header: &EvtxChunkHeader, first_unit: usize) -> bool {
    let live_end = header.free_space_offset as usize;
    let at = header.last_event_record_data_offset as usize;
    let id = header.last_event_record_id;
    at >= first_unit && whole_record_end(chunk, at, live_end, &(id..=id)).is_some()
}

/// Whether the records of `chunk` lead from its first compression unit, which holds
/// `first_unit` bytes of it, into the next one: a record lies across the end of the unit, with
/// its size at both of its ends, or one ends there and the record with the next ID starts
/// there. The ID of a record can be any here: a chunk that was being written over holds
/// records that its header does not expect.
///
/// A record across the end can also be one that a unit of another chunk of the same log ends,
/// with records of the same size at the same places. The search for the rest of a cut chunk
/// does not take it as proof for that reason (see the `fragments` module), and looks with
/// every cluster size. Here it counts: the scan keeps the way that it shows, unless that search
/// finds the chunk's units elsewhere.
fn records_lead_past(chunk: &[u8], header: &EvtxChunkHeader, first_unit: usize) -> bool {
    let live_end = (header.free_space_offset as usize).min(chunk.len());
    // The first record that reaches the end of the unit.
    let Some(record) = records_with(chunk, first_unit, live_end, 0..=u64::MAX)
        .find(|record| record.end >= first_unit)
    else {
        return false;
    };
    if record.end > first_unit {
        return true;
    }
    bytes::read_u64_le(chunk, record.start + 8)
        .and_then(|id| id.checked_add(1))
        .is_some_and(|next| whole_record_end(chunk, first_unit, live_end, &(next..=next)).is_some())
}

/// How much of `chunk` to keep so that no record that starts after `from` is cut short at its
/// end: up to the first that claims to go on past it, or all of it.
fn before_cut_record(chunk: &[u8], from: usize) -> usize {
    let finder = memchr::memmem::Finder::new(EVTX_RECORD_MAGIC);
    let from = from.min(chunk.len());
    finder
        .find_iter(&chunk[from..])
        .map(|at| from + at)
        .find(|&at| {
            bytes::read_u32_le(chunk, at + 4)
                .is_none_or(|size| at.saturating_add(size as usize) > chunk.len())
        })
        .unwrap_or(chunk.len())
}

/// How much of a chunk the compression unit that it starts in holds, with clusters of `size`.
pub(super) fn first_unit_len(size: u32) -> usize {
    size as usize * lznt1::CLUSTERS_PER_UNIT - CHUNK_IN_UNIT
}

/// Where the compression unit that holds the chunk's byte before `offset` ends in the chunk.
pub(super) fn unit_end(clusters: Clusters, offset: usize) -> usize {
    let unit = clusters.unit_size();
    let in_file = CHUNK_IN_UNIT + offset.max(1);
    (in_file.div_ceil(unit) * unit - CHUNK_IN_UNIT).min(EVTX_CHUNK_SIZE)
}

/// The whole records of `chunk`, with an ID in the range of its header, up to its free space
/// (see [`records_with`]).
pub(super) fn whole_records<'a>(
    chunk: &'a [u8],
    header: &EvtxChunkHeader,
) -> impl Iterator<Item = Range<usize>> + 'a {
    let live_end = (header.free_space_offset as usize).min(chunk.len());
    let ids = header.first_event_record_id..=header.last_event_record_id;
    records_with(chunk, live_end, live_end, ids)
}

/// The records of `chunk` that are whole with an ID in `ids` (see [`whole_record_end`]), in
/// order, found by their magic from the end of the chunk's header: past one that is not whole,
/// the search goes on after its magic. They start before `starts_end` and end by `live_end`.
fn records_with(
    chunk: &[u8],
    starts_end: usize,
    live_end: usize,
    ids: RangeInclusive<u64>,
) -> impl Iterator<Item = Range<usize>> + '_ {
    let finder = memchr::memmem::Finder::new(EVTX_RECORD_MAGIC);
    // Where the magic of the last record that can start ends.
    let search_end = starts_end
        .saturating_add(EVTX_RECORD_MAGIC.len() - 1)
        .min(live_end);
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    std::iter::from_fn(move || {
        while at < search_end {
            let found = at + finder.find(&chunk[at..search_end])?;
            match whole_record_end(chunk, found, live_end, &ids) {
                Some(end) => {
                    at = end;
                    return Some(found..end);
                }
                None => at = found + 1,
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashMap};
    use std::io::{Cursor, Read, Seek, SeekFrom};

    use super::super::tests::Counting;
    use super::super::{CHUNK_MAGIC, CarvedEvtx};
    use super::*;
    use crate::carve::ChunkOrigin;
    use crate::evtx_chunk::tests::set_record_id;
    use crate::evtx_parser::EVTX_FILE_HEADER_SIZE;
    use crate::{EvtxParser, ParserSettings};

    /// What [`CarvedEvtx::chunk_origins`] says of a chunk decoded from LZNT1 data.
    #[derive(Debug, PartialEq, Eq)]
    struct Lznt1Chunk {
        offset: u64,
        compressed_len: u64,
        cluster_size: Option<u32>,
    }

    /// Chunk `n` of `carved`, if it was decoded from LZNT1 data.
    fn compressed_chunk<R: Read + Seek>(carved: &CarvedEvtx<R>, n: u64) -> Option<Lznt1Chunk> {
        match carved.chunk_origins().nth(usize::try_from(n).ok()?)? {
            ChunkOrigin::Carved(chunk) => chunk.compression.map(|compression| Lznt1Chunk {
                offset: chunk.offset,
                compressed_len: compression.compressed_len,
                cluster_size: compression.cluster_size,
            }),
            _ => None,
        }
    }

    /// `samples/post-Security.evtx` (two chunks, 126 records) on NTFS volumes with each cluster
    /// size, compressed: the clusters of the volume that hold it, as
    /// `scripts/make_ntfs_compressed_fixture.sh` writes them. The last one starts 1536 bytes
    /// before its first cluster.
    const COMPRESSED: [(&[u8], u32, u32); 5] = [
        (
            include_bytes!("../../samples/ntfs_compressed/post-Security_c512.bin"),
            512,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/post-Security_c1024.bin"),
            1024,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/post-Security_c2048.bin"),
            2048,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/post-Security_c4096.bin"),
            4096,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/post-Security_c4096_lead1536.bin"),
            4096,
            1536,
        ),
    ];
    /// The same log, copied into a compressed folder on Windows Server 2025, on a volume with
    /// each cluster size: the clusters from its first to its last used one. Windows gives each
    /// compression unit its 16 clusters, and leaves the ones that the unit does not need free.
    const WINDOWS: [(&[u8], u32, u32); 4] = [
        (
            include_bytes!("../../samples/ntfs_compressed/windows_post-Security_c512.bin"),
            512,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/windows_post-Security_c1024.bin"),
            1024,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/windows_post-Security_c2048.bin"),
            2048,
            0,
        ),
        (
            include_bytes!("../../samples/ntfs_compressed/windows_post-Security_c4096.bin"),
            4096,
            0,
        ),
    ];
    const LOG: &[u8] = include_bytes!("../../samples/post-Security.evtx");

    /// Each record's JSON, by record ID. The chunks' CRC32s must match, and every record must
    /// parse.
    fn records(parser: EvtxParser<impl crate::evtx_parser::ReadSeek>) -> BTreeMap<u64, String> {
        let mut parser = parser.with_configuration(ParserSettings::new().validate_checksums(true));
        parser
            .records_json()
            .map(|record| {
                let record = record.unwrap();
                (record.event_record_id, record.data)
            })
            .collect()
    }

    /// Each record's JSON, by record ID, of the records that parse.
    fn records_of(
        mut parser: EvtxParser<impl crate::evtx_parser::ReadSeek>,
    ) -> BTreeMap<u64, String> {
        parser
            .records_json()
            .filter_map(|record| record.ok())
            .map(|record| (record.event_record_id, record.data))
            .collect()
    }

    fn carve(image: Vec<u8>) -> CarvedEvtx<Cursor<Vec<u8>>> {
        CarvedEvtx::new(Cursor::new(image)).unwrap()
    }

    #[test]
    fn every_record_comes_back_from_a_compressed_log_with_any_cluster_size() {
        let expected = records(EvtxParser::from_buffer(LOG.to_vec()).unwrap());
        assert_eq!(expected.len(), 126);
        for (image, cluster_size, phase) in COMPRESSED.into_iter().chain(WINDOWS) {
            let carved = carve(image.to_vec());
            assert_eq!(carved.chunk_offsets().len(), 2, "{cluster_size}");
            for (n, &offset) in carved.chunk_offsets().iter().enumerate() {
                let compressed = compressed_chunk(&carved, n as u64).unwrap();
                assert_eq!(compressed.offset, offset);
                // The records of the second chunk end 25080 bytes into it, in the first
                // compression unit with 2 and 4 KiB clusters: they do not tell those apart.
                let records_end = EvtxChunkHeader::from_bytes(log_chunk(n))
                    .unwrap()
                    .free_space_offset as usize;
                let known = records_end > first_unit_len(cluster_size);
                assert_eq!(
                    compressed.cluster_size,
                    known.then_some(cluster_size),
                    "{cluster_size} {n}"
                );
                let layout = carved.chunks[n].stored.layout().unwrap();
                if let Some(units) = layout.units {
                    assert_eq!(units.clusters.phase, phase);
                }
                // Compressed, it is much smaller than 64 KiB, but for the clusters that Windows
                // leaves free between its compression units.
                let gaps = match layout.units {
                    Some(units) if units.is_spread() => 48 * 1024,
                    _ => 0,
                };
                assert!(
                    compressed.compressed_len < 24 * 1024 + gaps,
                    "{compressed:?}"
                );
                assert!(image[offset as usize + 3..].starts_with(CHUNK_MAGIC));
            }
            assert_eq!(compressed_chunk(&carved, 2), None);
            let parser = EvtxParser::from_read_seek(carved).unwrap();
            assert_eq!(records(parser), expected, "{cluster_size}");
        }
    }

    #[test]
    fn the_decoded_chunks_are_those_of_the_log() {
        // The first chunk fills its 64 KiB: with 4 KiB clusters its last 4 KiB are in the next
        // compression unit, and with 512-byte clusters it takes 9.
        for (image, cluster_size, _) in COMPRESSED.into_iter().chain(WINDOWS) {
            let mut carved = carve(image.to_vec());
            let mut chunks = vec![0u8; 2 * EVTX_CHUNK_SIZE];
            carved
                .seek(SeekFrom::Start(EVTX_FILE_HEADER_SIZE as u64))
                .unwrap();
            carved.read_exact(&mut chunks).unwrap();
            for (n, chunk) in chunks.chunks(EVTX_CHUNK_SIZE).enumerate() {
                let from = EVTX_FILE_HEADER_SIZE + n * EVTX_CHUNK_SIZE;
                let original = &LOG[from..from + EVTX_CHUNK_SIZE];
                let header = EvtxChunkHeader::from_bytes(original).unwrap();
                let records_end = header.free_space_offset as usize;
                assert_eq!(
                    chunk[..records_end],
                    original[..records_end],
                    "{cluster_size} {n}"
                );
            }
        }
    }

    #[test]
    fn a_chunk_decodes_the_same_again_from_the_bytes_its_decode_looked_at() {
        // Each fixture's chunks as they are, damaged, and cut short: decoded when found, and
        // again as they are read, from `read_len` bytes alone, whole or their first 4 KiB.
        let mut decoded = 0;
        for (image, _, _) in COMPRESSED.into_iter().chain(WINDOWS) {
            let finder = memchr::memmem::Finder::new(CHUNK_MAGIC);
            for magic in finder.find_iter(image) {
                let start = magic - sub_block_before(&image[magic - 3..magic]).unwrap();
                let mut damaged = image.to_vec();
                damaged[(start + 15_000).min(image.len() - 1)] ^= 0x55;
                let mut cases = vec![image.to_vec(), damaged];
                cases.extend(
                    (5_000..image.len() - start)
                        .step_by(3_000)
                        .map(|len| image[..start + len].to_vec()),
                );
                for case in cases {
                    let input = &case[start..];
                    let input = &input[..input.len().min(MAX_INPUT_LEN)];
                    let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
                    let mut budget = u64::MAX;
                    let Some(found) = decode_chunk(
                        &case[..start],
                        input,
                        start as u64,
                        &mut None,
                        &mut budget,
                        &mut chunk,
                    ) else {
                        continue;
                    };
                    decoded += 1;
                    let layout = found.layout;
                    let data: Vec<Range<usize>> = layout.data.iter().collect();
                    assert_eq!(data.first().map(|data| data.start), Some(0));
                    assert_eq!(data.last().map(|data| data.end), Some(layout.input_len));
                    assert!(data.is_sorted_by(|a, b| a.end <= b.start));
                    assert!(layout.input_len <= layout.read_len);
                    assert!(layout.read_len <= input.len());
                    let mut again = vec![0xAAu8; EVTX_CHUNK_SIZE];
                    let mut redo = layout;
                    redo.decode(
                        &input[..layout.read_len],
                        start as u64,
                        &mut Prefix::default(),
                        &mut again,
                    );
                    assert!(again == chunk, "{start} {}", input.len());
                    let mut head = layout.first_sub_block();
                    let mut first = vec![0xAAu8; SUB_BLOCK_SIZE];
                    head.decode(
                        &input[..head.read_len],
                        start as u64,
                        &mut Prefix::default(),
                        &mut first,
                    );
                    assert!(first == chunk[..SUB_BLOCK_SIZE], "{start}");
                }
            }
        }
        assert!(decoded > 50, "{decoded}");
    }

    #[test]
    fn what_is_between_the_units_of_a_compressed_chunk_is_searched() {
        // Its first unit starts at 0 and ends before 0x6000, and its second starts at 0x10000.
        let (image, _, _) = WINDOWS[3];
        let mut image = image.to_vec();
        let other = include_bytes!("../../samples/ntfs_compressed/issue_201_c4096.bin");
        image[0x8000..][..other.len()].copy_from_slice(other);
        let lone = include_bytes!("../../samples/system.evtx");
        let lone = &lone[EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_HEADER_SIZE..];
        let len = u32::from_le_bytes(lone[4..8].try_into().unwrap()) as usize;
        image[0xC000..][..len].copy_from_slice(&lone[..len]);

        let carved = carve(image);
        assert_eq!(carved.chunk_offsets().len(), 3);
        assert_eq!(carved.chunk_offsets()[1], 0x8000 + 361);
        let lone_records = carved.lone_records();
        assert_eq!(lone_records.len(), 1, "{lone_records:?}");
        assert_eq!(lone_records[0].offset, 0xC000);
        let mut parser = EvtxParser::from_read_seek(carved).unwrap();
        assert_eq!(parser.records_json().flatten().count(), 126 + 1 + 1);
    }

    #[test]
    fn a_compressed_chunk_at_the_start_of_the_bytes_carried_to_the_next_block_is_carved() {
        // The bytes searched again with the next block start `MAX_INPUT_LEN - 1` before the
        // end of a block. A magic there is looked at with the next block, which must still
        // hold the start of its sub-block, before it.
        let (image, _, _) = COMPRESSED[3];
        let magic = 364 + 3;
        let carried = super::super::SCAN_BLOCK_SIZE - (MAX_INPUT_LEN - 1);
        for d in -1..=4isize {
            let pad = (carried as isize + d) as usize - magic;
            let mut source = vec![0u8; pad];
            source.extend_from_slice(image);
            source.resize(source.len() + (1 << 20), 0);
            let carved = carve(source);
            assert_eq!(carved.chunk_offsets().len(), 2, "{d}");
            assert_eq!(carved.chunk_offsets()[0], (pad + 364) as u64, "{d}");
        }
    }

    #[test]
    fn a_lone_record_takes_its_template_from_a_compressed_chunk() {
        // A record of the log's first chunk, after the compressed log, with another record ID
        // so that it is not one of the chunk's: its template is defined by an earlier record of
        // the chunk, and is read from the chunk decoded.
        let chunk = log_chunk(0);
        let header = EvtxChunkHeader::from_bytes(chunk).unwrap();
        let ids = header.first_event_record_id..=header.last_event_record_id;
        let whole: Vec<Range<usize>> = whole_records(chunk, &header).collect();
        let record = &chunk[whole[20].clone()];
        let id = bytes::read_u64_le(record, 8).unwrap();
        let new_id = 1_000_000;
        assert!(!ids.contains(&new_id));
        let mut lone = record.to_vec();
        lone[8..16].copy_from_slice(&new_id.to_le_bytes());

        let (image, _, _) = COMPRESSED[3];
        let mut source = image.to_vec();
        source.extend_from_slice(&noise(1000));
        let at = source.len() as u64;
        source.extend_from_slice(&lone);
        source.extend_from_slice(&noise(1000));
        let carved = carve(source);
        let chunk_offset = carved.chunk_offsets()[0];
        assert!(compressed_chunk(&carved, 0).is_some());
        let found = carved.lone_records();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].offset, at);
        assert_eq!(
            found[0].template,
            crate::carve::LoneTemplate::Matched {
                origin: crate::carve::TemplateOrigin::CarvedChunk {
                    offset: chunk_offset,
                },
                matched_by: crate::carve::MatchedBy::IdAndValueTypes,
            }
        );

        // It renders as the record of the log does, with its names.
        let mut rendered = records_of(EvtxParser::from_read_seek(carved).unwrap());
        let mut expected = records(EvtxParser::from_buffer(LOG.to_vec()).unwrap());
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        let mut got = json(&rendered.remove(&new_id).unwrap());
        let mut want = json(&expected.remove(&id).unwrap());
        assert!(want["Event"]["EventData"].is_object(), "{want}");
        for event in [&mut got, &mut want] {
            event["Event"]["System"]["EventRecordID"] = serde_json::Value::Null;
        }
        assert_eq!(got, want);
    }

    #[test]
    fn the_magic_in_a_compressed_stream_is_not_a_raw_chunk() {
        for (image, _, _) in COMPRESSED {
            let finder = memchr::memmem::Finder::new(CHUNK_MAGIC);
            let mut hits = 0;
            for at in finder.find_iter(image) {
                hits += 1;
                let mut raw = image[at..].to_vec();
                raw.resize(EVTX_CHUNK_SIZE, 0);
                assert!(looks_like_a_chunk(&raw).is_none(), "at {at}");
            }
            assert_eq!(hits, 2);
        }
    }

    #[test]
    fn compressed_and_raw_chunks_are_carved_together() {
        let (compressed, _, _) = COMPRESSED[0];
        let raw = include_bytes!("../../samples/security.evtx");
        let mut expected = records(EvtxParser::from_buffer(raw.to_vec()).unwrap());
        expected.extend(records(EvtxParser::from_buffer(LOG.to_vec()).unwrap()));

        // Noise, a log as it is, the compressed log at a sector, and the compressed log again
        // (a copy, which adds nothing).
        let mut image: Vec<u8> = (0..100_003u32).map(|i| (i * 7 + 3) as u8).collect();
        image.extend_from_slice(&raw[EVTX_FILE_HEADER_SIZE..]);
        image.resize(image.len().next_multiple_of(512) + 1024, 0x5A);
        let compressed_at = image.len();
        image.extend_from_slice(compressed);
        image.extend_from_slice(compressed);
        image.extend_from_slice(&[0; 4096]);

        let carved = carve(image);
        let offsets = carved.chunk_offsets();
        assert_eq!(offsets.len(), 26 + 2);
        assert!((0..26).all(|n| compressed_chunk(&carved, n).is_none()));
        assert_eq!(
            compressed_chunk(&carved, 26).unwrap().offset,
            compressed_at as u64 + 364
        );
        let parser = EvtxParser::from_read_seek(carved).unwrap();
        assert_eq!(records(parser), expected);
    }

    #[test]
    fn a_compressed_chunk_cut_short_keeps_its_whole_records() {
        let (image, _, _) = COMPRESSED[3];
        let expected = records(EvtxParser::from_buffer(LOG.to_vec()).unwrap());
        // Cut in the first chunk's data, every 1000 bytes. The more is left, the more comes
        // back.
        let mut most = 0;
        for len in (400..image.len()).step_by(1000) {
            let carved = carve(image[..len].to_vec());
            if carved.chunk_offsets().is_empty() {
                continue;
            }
            let found = records_of(EvtxParser::from_read_seek(carved).unwrap());
            for (id, json) in &found {
                assert_eq!(Some(json), expected.get(id), "cut at {len}");
            }
            assert!(found.len() >= most, "cut at {len}");
            most = found.len();
        }
        assert!(most > 100, "{most}");
    }

    #[test]
    fn a_damaged_compressed_chunk_keeps_its_records_around_the_damage() {
        let expected = records(EvtxParser::from_buffer(LOG.to_vec()).unwrap());
        for (image, cluster_size, _) in COMPRESSED {
            // A byte in the middle of the first chunk's LZNT1 data: its events CRC32 no longer
            // matches with any clusters, and its records still tell which clusters are right.
            let mut damaged = image.to_vec();
            let magic = image
                .windows(8)
                .position(|bytes| bytes == CHUNK_MAGIC)
                .unwrap();
            damaged[magic + 15_000] ^= 0x55;
            let carved = carve(damaged);
            assert_eq!(
                compressed_chunk(&carved, 0).unwrap().cluster_size,
                Some(cluster_size)
            );
            let found = records_of(EvtxParser::from_read_seek(carved).unwrap());
            let same = found
                .iter()
                .filter(|(id, json)| expected.get(id) == Some(json))
                .count();
            // A sub-block that the damage reaches decodes to other bytes from there on: the records
            // in those 4 KiB are not the log's, and the others are.
            assert!(same >= 100, "{cluster_size}: {same} of {}", found.len());
        }
    }

    #[test]
    fn damaged_compressed_data_does_not_panic() {
        // Bytes changed all over the first chunk's data, in a reproducible order.
        let (image, _, _) = COMPRESSED[0];
        let mut next = xorshift(0x2545F4914F6CDD1D);
        for _ in 0..300 {
            let mut damaged = image.to_vec();
            for _ in 0..1 + next() % 4 {
                let at = 364 + (next() % 21000) as usize;
                damaged[at] = next() as u8;
            }
            let carved = carve(damaged);
            if let Ok(mut parser) = EvtxParser::from_read_seek(carved) {
                for record in parser.records_json() {
                    let _ = record;
                }
            }
        }
    }

    #[test]
    fn crafted_sub_blocks_around_a_magic_do_not_panic() {
        let (image, _, _) = COMPRESSED[3];
        // The chunk's first compressed sub-block, as it is in the image.
        let first = &image[364..];
        let mut cases: Vec<Vec<u8>> = Vec::new();
        // A magic at offsets 0, 1 and 2 of the source, with as much of a header as fits.
        for keep in 0..3 {
            cases.push(first[3 - keep..].to_vec());
        }
        cases.push([&STORED_MAGIC[..], &[0u8; 100][..]].concat());
        // A sub-block that is longer than the source.
        cases.push([&[0xFF, 0xBF, 0x00][..], CHUNK_MAGIC, &[0u8; 10][..]].concat());
        // Back-references before the start, and one that overflows, right after the magic.
        for token in [0xFFFFu16, 0x0FFF, 0x8000] {
            let mut case = [&[0x40, 0xB0, 0x00][..], CHUNK_MAGIC, &[0x01][..]].concat();
            case.extend_from_slice(&token.to_le_bytes());
            case.extend_from_slice(&[0u8; 80]);
            cases.push(case);
        }
        // Sub-blocks of every length with the magic, then nothing, and then zeros.
        for len in [8usize, 100, 4095] {
            let mut case = lznt1::compressed_header(len).to_vec();
            case.push(0);
            case.extend_from_slice(CHUNK_MAGIC);
            cases.push(case.clone());
            case.resize(200_000, 0);
            cases.push(case);
        }
        for case in cases {
            let carved = carve(case);
            if let Ok(mut parser) = EvtxParser::from_read_seek(carved) {
                for record in parser.records_json() {
                    let _ = record;
                }
            }
        }
    }

    /// A sub-block stored as it is, with a chunk magic at its start.
    const STORED_MAGIC: [u8; 10] = [0xFF, 0x3F, b'E', b'l', b'f', b'C', b'h', b'n', b'k', 0];

    #[test]
    fn a_magic_at_the_start_of_the_source_is_decoded_when_a_sub_block_fits_before_it() {
        let (image, _, _) = COMPRESSED[3];
        let carved = carve(image[364..].to_vec());
        assert_eq!(carved.chunk_offsets().first(), Some(&0));
        assert!(compressed_chunk(&carved, 0).is_some());
    }

    #[test]
    fn which_magics_are_decoded() {
        assert_eq!(sub_block_before(&[0x12, 0xB3, 0x00]), Some(3));
        assert_eq!(sub_block_before(&[0x12, 0xB3, 0x01]), None);
        assert_eq!(sub_block_before(&[0x12, 0x33, 0x00]), None);
        assert_eq!(sub_block_before(&[0x00, 0xFF, 0x3F]), Some(2));
        assert_eq!(sub_block_before(&[0xFF, 0x3F]), Some(2));
        assert_eq!(sub_block_before(&[0x3F]), None);
        assert_eq!(sub_block_before(&[]), None);
        assert_eq!(sub_block_before(&[0, 0, 0]), None);
    }

    /// The chunks of `samples/post-Security.evtx`, without its file header.
    fn log_chunk(n: usize) -> &'static [u8] {
        let from = EVTX_FILE_HEADER_SIZE + n * EVTX_CHUNK_SIZE;
        &LOG[from..from + EVTX_CHUNK_SIZE]
    }

    /// The records of chunk `n` of `samples/post-Security.evtx`.
    fn log_chunk_records(n: usize) -> BTreeMap<u64, String> {
        let header = EvtxChunkHeader::from_bytes(log_chunk(n)).unwrap();
        records(EvtxParser::from_buffer(LOG.to_vec()).unwrap())
            .into_iter()
            .filter(|(id, _)| {
                (header.first_event_record_id..=header.last_event_record_id).contains(id)
            })
            .collect()
    }

    /// An LZNT1 sub-block for `data` (4 KiB): greedy, with the longest match among the last
    /// places each 3 bytes were seen. Stored as it is when that is not shorter.
    fn encode_sub_block(data: &[u8]) -> Vec<u8> {
        assert_eq!(data.len(), SUB_BLOCK_SIZE);
        let mut payload = Vec::new();
        let mut seen: HashMap<[u8; 3], Vec<usize>> = HashMap::new();
        let mut pos = 0;
        let see = |seen: &mut HashMap<[u8; 3], Vec<usize>>, at: usize| {
            if at + 3 <= data.len() {
                seen.entry([data[at], data[at + 1], data[at + 2]])
                    .or_default()
                    .push(at);
            }
        };
        while pos < data.len() {
            let flags_at = payload.len();
            payload.push(0u8);
            for bit in 0..8 {
                if pos >= data.len() {
                    break;
                }
                let offset_bits =
                    (usize::BITS - pos.saturating_sub(1).leading_zeros()).clamp(4, 12);
                let length_bits = 16 - offset_bits;
                let max_len = (1usize << length_bits) - 1 + 3;
                let max_offset = 1usize << offset_bits;
                let mut best = (0usize, 0usize);
                if pos + 3 <= data.len() {
                    let key = [data[pos], data[pos + 1], data[pos + 2]];
                    for &from in seen.get(&key).into_iter().flatten().rev().take(32) {
                        let offset = pos - from;
                        if offset > max_offset {
                            break;
                        }
                        let mut len = 0;
                        while pos + len < data.len()
                            && len < max_len
                            && data[from + len] == data[pos + len]
                        {
                            len += 1;
                        }
                        if len > best.0 {
                            best = (len, offset);
                        }
                    }
                }
                if best.0 >= 3 {
                    let token = ((best.1 - 1) << length_bits) | (best.0 - 3);
                    payload.extend_from_slice(&(token as u16).to_le_bytes());
                    payload[flags_at] |= 1 << bit;
                    for at in pos..pos + best.0 {
                        see(&mut seen, at);
                    }
                    pos += best.0;
                } else {
                    payload.push(data[pos]);
                    see(&mut seen, pos);
                    pos += 1;
                }
            }
        }
        if payload.len() >= SUB_BLOCK_SIZE {
            let mut stored = lznt1::STORED_HEADER.to_le_bytes().to_vec();
            stored.extend_from_slice(data);
            return stored;
        }
        [&lznt1::compressed_header(payload.len())[..], &payload].concat()
    }

    /// Numbers that look random, the same each time from the same `state`.
    fn xorshift(mut state: u64) -> impl FnMut() -> u64 {
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    /// `len` bytes that do not compress, the same each time.
    fn noise(len: usize) -> Vec<u8> {
        let mut next = xorshift(0x9E37_79B9_7F4A_7C15);
        (0..len).map(|_| (next() >> 24) as u8).collect()
    }

    /// The length of the sub-block at the start of `data`.
    fn sub_block_len(data: &[u8]) -> usize {
        lznt1::sub_block_len(data).unwrap()
    }

    /// How a log is laid out by [`ntfs_compress`].
    struct Volume {
        cluster: usize,
        /// The compression units stored as they are, by number.
        raw_units: Vec<usize>,
        /// Whether a unit whose data ends on a cluster boundary gets its end marker in a cluster
        /// of its own, as ntfs-3g writes it.
        marker_on_boundary: bool,
    }

    impl Volume {
        /// A volume with clusters of `cluster` bytes and every unit compressed, as ntfs-3g
        /// writes them.
        fn new(cluster: usize) -> Volume {
            Volume {
                cluster,
                raw_units: vec![],
                marker_on_boundary: true,
            }
        }
    }

    /// `file` as NTFS would store it compressed on a volume that starts at offset 0, without
    /// fragments.
    fn ntfs_compress(file: &[u8], volume: &Volume) -> Vec<u8> {
        let unit = volume.cluster * lznt1::CLUSTERS_PER_UNIT;
        let mut image = Vec::new();
        for (number, data) in file.chunks(unit).enumerate() {
            let mut data = data.to_vec();
            data.resize(unit, 0);
            let compressed: Vec<u8> = data
                .chunks(SUB_BLOCK_SIZE)
                .flat_map(encode_sub_block)
                .collect();
            if volume.raw_units.contains(&number) || compressed.len() > unit - volume.cluster {
                image.extend_from_slice(&data);
                continue;
            }
            image.extend_from_slice(&compressed);
            if image.len() % volume.cluster != 0 || volume.marker_on_boundary {
                image.extend_from_slice(&[0, 0]);
            }
            image.resize(image.len().next_multiple_of(volume.cluster), 0);
        }
        image
    }

    /// A log file made of a file header sub-block (`header`) and `chunks`.
    fn log_file(header: &[u8], chunks: &[&[u8]]) -> Vec<u8> {
        let mut file = header.to_vec();
        file.resize(EVTX_FILE_HEADER_SIZE, 0);
        for chunk in chunks {
            file.extend_from_slice(chunk);
        }
        file
    }

    #[test]
    fn a_raw_chunk_after_bytes_that_look_like_a_sub_block_header_is_carved_raw() {
        let expected = records(EvtxParser::from_buffer(LOG.to_vec()).unwrap());
        // A stored sub-block's header, and a compressed one's with its flag byte.
        for before in [&[0xFF, 0x3F][..], &[0x10, 0xB0, 0x00][..]] {
            let mut image = vec![0u8; 1024 - before.len()];
            image.extend_from_slice(before);
            image.extend_from_slice(
                &LOG[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 2 * EVTX_CHUNK_SIZE],
            );
            let carved = carve(image);
            assert_eq!(
                carved.chunk_offsets(),
                [1024, 1024 + EVTX_CHUNK_SIZE as u64],
                "{before:?}"
            );
            assert_eq!(compressed_chunk(&carved, 0), None);
            assert_eq!(
                records(EvtxParser::from_read_seek(carved).unwrap()),
                expected,
                "{before:?}"
            );
        }
    }

    #[test]
    fn a_compressed_chunk_whose_first_sub_block_is_stored_is_not_read_as_it_is() {
        // The chunk's first sub-block is stored as it is, and the rest of its data is damaged:
        // its whole records end within its first 4 KiB, both as it is and decoded. The bytes
        // after that sub-block are LZNT1 data, not the chunk's records or slack.
        let chunk = log_chunk(1);
        let mut image = encode_sub_block(&LOG[..SUB_BLOCK_SIZE]);
        let start = image.len();
        image.extend_from_slice(&lznt1::STORED_HEADER.to_le_bytes());
        image.extend_from_slice(&chunk[..SUB_BLOCK_SIZE]);
        image.extend_from_slice(&noise(2 * EVTX_CHUNK_SIZE));
        let mut carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [start as u64]);
        assert!(compressed_chunk(&carved, 0).is_some());
        let mut read = vec![0u8; EVTX_CHUNK_SIZE];
        carved
            .seek(SeekFrom::Start(EVTX_FILE_HEADER_SIZE as u64))
            .unwrap();
        carved.read_exact(&mut read).unwrap();
        assert!(read[SUB_BLOCK_SIZE..].iter().all(|&b| b == 0));
        assert_eq!(read[..512], chunk[..512]);
    }

    /// The records of the log's first chunk that end within its first `len` bytes.
    fn log_chunk_records_within(len: usize) -> BTreeMap<u64, String> {
        let chunk = log_chunk(0);
        let header = EvtxChunkHeader::from_bytes(chunk).unwrap();
        let whole = whole_records(chunk, &header)
            .take_while(|record| record.end <= len)
            .count();
        log_chunk_records(0).into_iter().take(whole).collect()
    }

    #[test]
    fn another_logs_records_after_a_cut_compressed_chunk_do_not_make_it_a_raw_chunk() {
        // The first compression unit of the log's first chunk, which holds 4 KiB of the chunk
        // with 512-byte clusters and 12 KiB with 1 KiB clusters. Its first sub-block is stored
        // as it is, so the chunk's header and first 4 KiB read as a raw chunk's too. The file
        // is cut after the unit. Further on lie records of another log, with IDs that the
        // chunk's header expects, and they hold more bytes than the chunk's own records after
        // its first 4 KiB.
        let chunk = log_chunk(0);
        for (cluster, in_unit) in [(512, 2), (1024, 16)] {
            let first_unit = first_unit_len(cluster);
            let mut image = encode_sub_block(&LOG[..SUB_BLOCK_SIZE]);
            let start = image.len();
            image.extend_from_slice(&lznt1::STORED_HEADER.to_le_bytes());
            image.extend_from_slice(&chunk[..SUB_BLOCK_SIZE]);
            for sub_block in chunk[SUB_BLOCK_SIZE..first_unit].chunks(SUB_BLOCK_SIZE) {
                image.extend_from_slice(&encode_sub_block(sub_block));
            }
            image.extend_from_slice(&[0, 0]);
            image.resize(20 * 1024 + 100, 0);
            for id in 30..54 {
                image.extend_from_slice(&bare_record(id, 500));
            }
            image.resize(128 * 1024, 0);
            let carved = carve(image);
            assert_eq!(carved.chunk_offsets(), [start as u64], "{cluster}");
            assert_eq!(
                compressed_chunk(&carved, 0).unwrap().cluster_size,
                None,
                "{cluster}"
            );

            // It keeps the records of its first unit, and none of the other log's.
            let expected = log_chunk_records_within(first_unit);
            assert_eq!(expected.len(), in_unit, "{cluster}");
            assert_eq!(
                records_of(EvtxParser::from_read_seek(carved).unwrap()),
                expected,
                "{cluster}"
            );
        }
    }

    #[test]
    fn a_cut_raw_chunk_after_bytes_that_look_like_a_sub_block_header_is_carved_raw() {
        // The chunk's events CRC32 does not match, as it is cut after 20 KiB. A record lies
        // across the end of its first 4 KiB, so what follows them is the chunk's as it is.
        let chunk = log_chunk(0);
        let cut = 20 * 1024;
        let mut image = vec![0u8; 1024 - 2];
        image.extend_from_slice(&lznt1::STORED_HEADER.to_le_bytes());
        image.extend_from_slice(&chunk[..cut]);
        image.extend_from_slice(&noise(2 * EVTX_CHUNK_SIZE));
        let carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [1024]);
        assert_eq!(compressed_chunk(&carved, 0), None);
        let expected = log_chunk_records_within(cut);
        assert!(expected.len() > 16);
        assert_eq!(
            records_of(EvtxParser::from_read_seek(carved).unwrap()),
            expected
        );
    }

    #[test]
    fn magics_after_sub_block_headers_cost_no_more_reads() {
        // Every magic in it has a compressed sub-block's header before it, and none is a chunk.
        let pattern = [&[0x10, 0xB0, 0x00][..], CHUNK_MAGIC].concat();
        let image: Vec<u8> = pattern.iter().copied().cycle().take(4 << 20).collect();
        let len = image.len() as u64;
        let carved = CarvedEvtx::new(Counting::new(Cursor::new(image))).unwrap();
        assert!(carved.chunk_offsets().is_empty());
        let read = carved.source.bytes;
        assert!(read <= 2 * len, "{read} bytes read of {len}");
    }

    #[test]
    fn chunk_headers_that_are_not_chunks_cost_a_bounded_decode() {
        // The first sub-block of a compressed chunk, again and again: each copy has a chunk
        // header that holds up, and the chunk's events CRC32 matches in none.
        let (image, _, _) = COMPRESSED[3];
        let first = &image[364..364 + sub_block_len(&image[364..])];
        let source: Vec<u8> = first.iter().copied().cycle().take(4 << 20).collect();
        let len = source.len() as u64;
        let carved = CarvedEvtx::new(Counting::new(Cursor::new(source.clone()))).unwrap();
        let read = carved.source.bytes;
        assert!(read <= 2 * len, "{read} bytes read of {len}");
        assert!(!carved.chunk_offsets().is_empty());

        // Each decode of the chunk's compression units takes from the budget, and none is
        // tried without it: then only the first sub-block is kept. With it, the copies of the
        // sub-block after the first hold whole records.
        let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
        let mut budget = 3 * EVTX_CHUNK_SIZE as u64;
        let decoded = decode_chunk(&[], &source, 0, &mut None, &mut budget, &mut chunk).unwrap();
        assert!(budget < EVTX_CHUNK_SIZE as u64, "{budget}");
        assert!(decoded.layout.decoded_len > SUB_BLOCK_SIZE);
        let mut budget = 0;
        let decoded = decode_chunk(&[], &source, 0, &mut None, &mut budget, &mut chunk).unwrap();
        assert_eq!(decoded.layout.units, None);
        assert_eq!(decoded.layout.input_len, first.len());
        assert_eq!(
            decoded.layout.data.iter().collect::<Vec<_>>(),
            [0..first.len()]
        );
    }

    #[test]
    fn records_within_the_first_4_kib_do_not_tell_the_cluster_size() {
        // `samples/issue_201.evtx` has one record, which ends 3288 bytes into its chunk.
        let image = include_bytes!("../../samples/ntfs_compressed/issue_201_c4096.bin").to_vec();
        let carved = carve(image.clone());
        assert_eq!(compressed_chunk(&carved, 0).unwrap().cluster_size, None);

        // The sub-blocks after its first one are another log's: they are not this chunk's.
        let (other, _, _) = COMPRESSED[3];
        assert_eq!(carved.chunk_offsets(), [361]);
        let mut image = image[..361 + sub_block_len(&image[361..])].to_vec();
        image.extend_from_slice(&other[364 + sub_block_len(&other[364..])..]);
        let mut carved = carve(image);
        assert_eq!(carved.chunk_offsets()[0], 361);
        let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
        carved
            .seek(SeekFrom::Start(EVTX_FILE_HEADER_SIZE as u64))
            .unwrap();
        carved.read_exact(&mut chunk).unwrap();
        assert!(chunk[SUB_BLOCK_SIZE..].iter().all(|&b| b == 0));
    }

    #[test]
    fn records_within_the_first_unit_of_two_cluster_sizes_do_not_tell_the_cluster_size() {
        // The records of the log's second chunk end 25080 bytes into it: in the first
        // compression unit with 2 and 4 KiB clusters (28 and 60 KiB of the chunk), which
        // decode them the same, and past it with 1 KiB clusters (12 KiB).
        let chunk = log_chunk(1);
        let records_end = EvtxChunkHeader::from_bytes(chunk)
            .unwrap()
            .free_space_offset as usize;
        assert_eq!(records_end, 25080);
        for (cluster, expected) in [(1024, Some(1024)), (2048, None), (4096, None)] {
            let volume = Volume::new(cluster);
            let image = ntfs_compress(&log_file(&LOG[..EVTX_FILE_HEADER_SIZE], &[chunk]), &volume);
            let mut carved = carve(image);
            assert_eq!(carved.chunk_offsets().len(), 1, "{cluster}");
            let compressed = compressed_chunk(&carved, 0).unwrap();
            assert_eq!(compressed.cluster_size, expected, "{cluster}");
            let mut read = vec![0u8; EVTX_CHUNK_SIZE];
            carved
                .seek(SeekFrom::Start(EVTX_FILE_HEADER_SIZE as u64))
                .unwrap();
            carved.read_exact(&mut read).unwrap();
            assert_eq!(read[..records_end], chunk[..records_end], "{cluster}");
            // Of an unknown cluster size, what every size that fits agrees on: the first
            // unit with 2 KiB clusters.
            if expected.is_none() {
                assert!(read[28 * 1024..].iter().all(|&b| b == 0), "{cluster}");
            }
            carved.seek(SeekFrom::Start(0)).unwrap();
            assert_eq!(
                records(EvtxParser::from_read_seek(carved).unwrap()),
                log_chunk_records(1),
                "{cluster}"
            );
        }
    }

    /// `samples/Microsoft-Windows-HelloForBusiness%4Operational.evtx`. The header of its one
    /// chunk has 20 records, which end 10072 bytes into the chunk. The sample holds the first
    /// five, which end 3984 bytes into it, and zeros after the first 4 KiB.
    const CUT_LOG: &[u8] =
        include_bytes!("../../samples/Microsoft-Windows-HelloForBusiness%4Operational.evtx");

    /// The first compression unit of [`CUT_LOG`] with 4 KiB clusters, which takes one cluster,
    /// and 16 clusters of 512 bytes after its start the first chunk of
    /// `samples/post-Security.evtx` as it is. With 512-byte clusters and the units 16 clusters
    /// apart, that is where the second unit of the cut chunk would be, stored as it is. The
    /// first records of the other chunk have IDs that the cut chunk's header expects.
    fn cut_log_before_another_logs_chunk() -> Vec<u8> {
        let volume = Volume::new(4096);
        let unit = volume.cluster * lznt1::CLUSTERS_PER_UNIT;
        let mut image = ntfs_compress(&CUT_LOG[..unit], &volume);
        assert_eq!(image.len(), volume.cluster);
        image.resize(512 * lznt1::CLUSTERS_PER_UNIT, 0);
        image.extend_from_slice(log_chunk(0));
        image
    }

    #[test]
    fn a_record_of_another_log_where_a_second_unit_could_be_does_not_tell_the_cluster_size() {
        let image = cut_log_before_another_logs_chunk();
        let start = sub_block_len(&image);
        let other = 512 * lznt1::CLUSTERS_PER_UNIT;
        let mut carved = carve(image);
        assert_eq!(carved.chunk_offsets(), [start as u64, other as u64]);
        assert_eq!(compressed_chunk(&carved, 0).unwrap().cluster_size, None);
        assert_eq!(compressed_chunk(&carved, 1), None);

        // The cut chunk keeps its five records, and nothing of the other chunk.
        let chunk = &CUT_LOG[EVTX_FILE_HEADER_SIZE..];
        let mut read = vec![0u8; EVTX_CHUNK_SIZE];
        carved
            .seek(SeekFrom::Start(EVTX_FILE_HEADER_SIZE as u64))
            .unwrap();
        carved.read_exact(&mut read).unwrap();
        assert_eq!(read[..3984], chunk[..3984]);
        assert!(read[SUB_BLOCK_SIZE..].iter().all(|&b| b == 0));
        carved.seek(SeekFrom::Start(0)).unwrap();
        let mut parser = EvtxParser::from_read_seek(carved).unwrap();
        let records: Vec<u64> = parser
            .records_json()
            .map(|record| record.unwrap().event_record_id)
            .collect();
        assert_eq!(records, (1..=5).chain(1..=102).collect::<Vec<u64>>());
    }

    #[test]
    fn of_a_way_that_the_records_do_not_show_only_the_first_unit_is_the_chunks() {
        // No way to decode it shows records past its first unit, so the source after that unit
        // is not the chunk's: neither the other log's chunk nor what is between them.
        let image = cut_log_before_another_logs_chunk();
        let start = sub_block_len(&image);
        let (before, input) = image.split_at(start);
        let first_sub_block = sub_block_len(input);
        let mut unit = 0;
        while input[unit..unit + 2] != [0, 0] {
            unit += sub_block_len(&input[unit..]);
        }
        // The way tried first is the one that holds up best, as the others hold up no better:
        // with 4 KiB clusters, or with the clusters of the chunk before, here 512 bytes and
        // the units 16 clusters apart.
        let spread_512 = spread_ways(before, start as u64)
            .into_iter()
            .find(|units| units.clusters.size == 512)
            .map(|units| Preferred {
                clusters: units.clusters,
                spread: true,
            });
        assert!(spread_512.is_some());
        // The same when the source ends before a second unit could start.
        for input in [input, &input[..unit + 2]] {
            for (mut preferred, data_len) in [(None, unit), (spread_512, first_sub_block)] {
                let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
                let mut budget = u64::MAX;
                let start = start as u64;
                let decoded = decode_chunk(
                    before,
                    input,
                    start,
                    &mut preferred,
                    &mut budget,
                    &mut chunk,
                );
                let decoded = decoded.unwrap();
                assert_eq!(decoded.layout.units, None);
                assert_eq!(decoded.held, 3984);
                assert_eq!(decoded.data_len, data_len);
                assert_eq!(decoded.layout.gaps().count(), 0);
            }
        }
    }

    /// Carves `chunk`, a damaged copy of the log's first chunk, from a log that holds it alone,
    /// compressed with 1 KiB clusters: its first compression unit holds its first 12 KiB. The
    /// carve must tell the cluster size, and give the records that the damaged chunk gives
    /// when it is read as a log, some of them from after its first unit.
    fn carves_past_the_first_unit(chunk: &[u8]) {
        let log = log_file(&LOG[..EVTX_FILE_HEADER_SIZE], &[chunk]);
        let carved = carve(ntfs_compress(&log, &Volume::new(1024)));
        assert_eq!(carved.chunk_offsets().len(), 1);
        assert_eq!(
            compressed_chunk(&carved, 0).unwrap().cluster_size,
            Some(1024)
        );
        let expected = records_of(EvtxParser::from_buffer(log).unwrap());
        assert_eq!(
            records_of(EvtxParser::from_read_seek(carved).unwrap()),
            expected
        );
        let header = EvtxChunkHeader::from_bytes(chunk).unwrap();
        let past_first_unit = whole_records(chunk, &header)
            .filter(|record| record.start > first_unit_len(1024))
            .filter_map(|record| bytes::read_u64_le(chunk, record.start + 8))
            .any(|id| expected.contains_key(&id));
        assert!(past_first_unit);
    }

    #[test]
    fn the_last_record_in_its_place_tells_the_cluster_size_past_damage_at_the_first_units_end() {
        // The log was damaged before it was compressed: zeros where the records around the
        // end of the first unit were, so none of them leads into the second unit. The chunk's
        // last record is where its header has it, eight units on.
        let mut chunk = log_chunk(0).to_vec();
        let header = EvtxChunkHeader::from_bytes(&chunk).unwrap();
        let damaged: Vec<Range<usize>> = whole_records(&chunk, &header)
            .filter(|record| record.start < 14_000 && record.end > 11_000)
            .collect();
        assert!(damaged[0].start < first_unit_len(1024));
        chunk[damaged[0].start..damaged[damaged.len() - 1].end].fill(0);
        carves_past_the_first_unit(&chunk);
    }

    #[test]
    fn a_record_that_the_header_does_not_expect_leads_into_the_second_unit() {
        // A chunk that was being written over when the log was copied holds records with IDs
        // outside the range of its header. Here the record across the end of the first unit is
        // one, and the chunk's last record another.
        let mut chunk = log_chunk(0).to_vec();
        let header = EvtxChunkHeader::from_bytes(&chunk).unwrap();
        let first_unit = first_unit_len(1024);
        let across = whole_records(&chunk, &header)
            .find(|record| record.start < first_unit && record.end > first_unit)
            .unwrap();
        let last = header.last_event_record_data_offset as usize;
        for at in [across.start, last] {
            set_record_id(
                &mut chunk,
                at,
                header.last_event_record_id + 1000 + at as u64,
            );
        }
        carves_past_the_first_unit(&chunk);
    }

    /// A record of `size` bytes with the ID `id`: its header, zeros, and its size again.
    fn bare_record(id: u64, size: usize) -> Vec<u8> {
        let mut record = vec![0u8; size];
        record[..4].copy_from_slice(EVTX_RECORD_MAGIC);
        record[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        record[8..16].copy_from_slice(&id.to_le_bytes());
        record[size - 4..].copy_from_slice(&(size as u32).to_le_bytes());
        record
    }

    #[test]
    fn records_lead_into_the_second_unit_across_its_start_or_with_the_next_id_there() {
        let first_unit = first_unit_len(512);
        let mut header = EvtxChunkHeader::from_bytes(log_chunk(0)).unwrap();
        header.free_space_offset = 2 * first_unit as u32;
        // Each record: where it starts, its ID and its size.
        let leads = |records: &[(usize, u64, usize)]| {
            let mut chunk = vec![0u8; 2 * first_unit];
            for &(at, id, size) in records {
                chunk[at..at + size].copy_from_slice(&bare_record(id, size));
            }
            records_lead_past(&chunk, &header, first_unit)
        };
        // One lies across the end of the first unit, whatever its ID.
        assert!(leads(&[(first_unit - 100, 7_000_000, 200)]));
        assert!(leads(&[(first_unit - 1, 7, 200)]));
        // One ends there, and the next one starts there.
        assert!(leads(&[(first_unit - 200, 7, 200), (first_unit, 8, 200)]));
        // Not the next one: it is a record of another log, at the start of a unit.
        assert!(!leads(&[(first_unit - 200, 7, 200), (first_unit, 9, 200)]));
        assert!(!leads(&[(first_unit, 8, 200)]));
        // A record somewhere in the second unit.
        assert!(!leads(&[
            (first_unit - 200, 7, 200),
            (first_unit + 8, 8, 200)
        ]));
        assert!(!leads(&[(first_unit - 300, 7, 200), (first_unit, 8, 200)]));
        assert!(!leads(&[(first_unit - 200, 7, 200)]));
    }

    #[test]
    fn the_last_record_shows_a_later_unit_only_in_its_place_with_its_id() {
        let first_unit = first_unit_len(512);
        let mut header = EvtxChunkHeader::from_bytes(log_chunk(0)).unwrap();
        header.free_space_offset = 2 * first_unit as u32;
        header.last_event_record_id = 8;
        let mut is_past = |last: usize, at: usize, id: u64| {
            header.last_event_record_data_offset = last as u32;
            let mut chunk = vec![0u8; 2 * first_unit];
            chunk[at..at + 200].copy_from_slice(&bare_record(id, 200));
            last_record_is_past(&chunk, &header, first_unit)
        };
        assert!(is_past(first_unit + 8, first_unit + 8, 8));
        assert!(is_past(first_unit, first_unit, 8));
        // Another record there, the record elsewhere, and the record in the first unit.
        assert!(!is_past(first_unit + 8, first_unit + 8, 7));
        assert!(!is_past(first_unit + 8, first_unit + 16, 8));
        assert!(!is_past(first_unit - 8, first_unit - 8, 8));
    }

    #[test]
    fn a_unit_stored_as_it_is_after_a_unit_that_fills_its_clusters_is_read() {
        // 512-byte clusters: the chunk's first unit is its first 4 KiB, and its second, stored
        // as it is (it starts with two zeros), starts right where the first one's data ends,
        // with no end marker between them. The file header's sub-block is made as long as it
        // takes for that.
        let volume = Volume {
            cluster: 512,
            raw_units: vec![1],
            marker_on_boundary: false,
        };
        let chunk = log_chunk(0);
        let first_unit_ends = |header: &[u8]| {
            let unit = encode_sub_block(&log_file(header, &[])[..SUB_BLOCK_SIZE]).len()
                + encode_sub_block(&chunk[..SUB_BLOCK_SIZE]).len();
            unit % volume.cluster == 0
        };
        let header = (0..2000usize)
            .map(noise)
            .find(|header| first_unit_ends(header))
            .unwrap();
        let image = ntfs_compress(&log_file(&header, &[chunk]), &volume);
        let carved = carve(image);
        assert_eq!(carved.chunk_offsets().len(), 1);
        assert_eq!(
            compressed_chunk(&carved, 0).unwrap().cluster_size,
            Some(512)
        );
        assert_eq!(
            records(EvtxParser::from_read_seek(carved).unwrap()),
            log_chunk_records(0)
        );
    }

    #[test]
    fn a_compressed_and_a_raw_copy_of_a_chunk_are_one_chunk() {
        // The raw copy has something in its slack, past what the compressed copy keeps.
        let (compressed, _, _) = COMPRESSED[3];
        let mut raw = log_chunk(1).to_vec();
        raw[62_000..62_010].fill(0xAB);
        let mut image = compressed.to_vec();
        image.extend_from_slice(&[0; 4096]);
        let raw_at = image.len() as u64;
        image.extend_from_slice(&raw);
        image.extend_from_slice(&[0; 4096]);
        let carved = carve(image);
        // Chunk 0 compressed, and chunk 1 from its raw copy, which holds more.
        assert_eq!(carved.chunk_offsets().len(), 2);
        assert!(compressed_chunk(&carved, 0).is_some());
        assert_eq!(carved.chunk_offsets()[1], raw_at);
        assert_eq!(compressed_chunk(&carved, 1), None);
    }

    #[test]
    fn a_magic_inside_the_data_of_a_compressed_chunk_is_not_carved() {
        // Chunk 1's slack holds, among bytes that do not compress, the start of chunk 0 as it is
        // compressed: a sub-block with a chunk header that holds up.
        let (other, _, _) = COMPRESSED[3];
        let other_first = sub_block_len(&other[364..]);
        let mut chunk = log_chunk(1).to_vec();
        let slack = 7 * SUB_BLOCK_SIZE;
        chunk[slack..slack + SUB_BLOCK_SIZE].copy_from_slice(&noise(SUB_BLOCK_SIZE));
        chunk[slack + 100..slack + 100 + other_first]
            .copy_from_slice(&other[364..364 + other_first]);
        let image = ntfs_compress(&log_file(&[], &[&chunk]), &Volume::new(4096));
        let embedded = &other[364..364 + other_first];
        assert!(image.windows(embedded.len()).any(|bytes| bytes == embedded));
        let carved = carve(image);
        assert_eq!(carved.chunk_offsets().len(), 1);
        assert_eq!(
            records(EvtxParser::from_read_seek(carved).unwrap()),
            log_chunk_records(1)
        );
    }
}
