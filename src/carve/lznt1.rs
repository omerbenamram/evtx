//! LZNT1, the compression of NTFS compressed files, and the layout of its compression units on
//! disk.
//!
//! NTFS compresses a file in compression units of 16 clusters. A unit that compresses to at
//! least one cluster less is stored as a run of LZNT1 sub-blocks, each of which decodes to
//! 4 KiB, followed by unused space up to the next cluster. A unit that does not compress is
//! stored as it is, in 16 clusters, and a unit of zeros is not stored at all.
//!
//! A sub-block starts with a 2-byte little-endian header: the low 12 bits are its length less
//! 3 (with the header, so the length of what follows less 1), bits 12 to 14 are always `0b011`,
//! and bit 15 says whether it is compressed. A sub-block that is not compressed holds its 4 KiB
//! as they are. A header of zero ends the unit, and the rest of it decodes to zeros.
//!
//! In a compressed sub-block, a flag byte comes before each group of 8 tokens. A clear bit is a
//! literal byte; a set bit is a 2-byte back-reference into the sub-block's own output, whose
//! split between offset and length depends on how much of the sub-block has been decoded: the
//! offset has 4 bits up to 16 bytes, and one more each time that doubles, up to 12.
//!
//! This follows the decoder of ntfs-3g (`ntfs_decompress`): a compressed sub-block that decodes
//! to less than 4 KiB is filled with zeros to 4 KiB, and one stored as it is must hold 4 KiB.
//! Unlike it, a sub-block whose tokens are damaged keeps what it decoded to before the damage,
//! and the sub-blocks after it are still decoded: each header says where the next one starts.

use std::ops::Range;

/// How much a sub-block decodes to.
pub(crate) const SUB_BLOCK_SIZE: usize = 4096;
/// How many bytes a sub-block takes at most, with its header.
pub(crate) const MAX_SUB_BLOCK_LEN: usize = 2 + SUB_BLOCK_SIZE;
/// How many clusters a compression unit has.
pub(crate) const CLUSTERS_PER_UNIT: usize = 16;
/// The header of a sub-block stored as it is: 4096 bytes, not compressed.
pub(crate) const STORED_HEADER: u16 = 0x3FFF;
/// The cluster sizes that NTFS compression allows, the most common first.
pub(crate) const CLUSTER_SIZES: [u32; 4] = [4096, 2048, 1024, 512];

/// Why a sub-block could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    /// The header is zero: the compression unit has no more sub-blocks.
    End,
    /// The header is not that of a sub-block.
    BadHeader,
    /// The input ends before the sub-block does.
    Truncated,
    /// A back-reference points before the start of the sub-block.
    BadBackReference,
    /// The sub-block decodes to more than 4 KiB.
    Overflow,
}

/// How a sub-block's payload is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Encoding {
    /// As LZNT1 tokens.
    Compressed,
    /// As it is: 4 KiB that did not compress.
    Stored,
}

/// What the 2-byte header of a sub-block says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubBlockHeader {
    pub(crate) encoding: Encoding,
    /// How many bytes of payload follow the header.
    pub(crate) payload_len: usize,
}

/// The header of a sub-block, if `header` is one.
pub(crate) fn parse_header(header: u16) -> Option<SubBlockHeader> {
    (header & 0x7000 == 0x3000).then_some(SubBlockHeader {
        encoding: if header & 0x8000 != 0 {
            Encoding::Compressed
        } else {
            Encoding::Stored
        },
        payload_len: usize::from(header & 0x0FFF) + 1,
    })
}

/// How many bytes the sub-block at the start of `input` takes, with its header, if its header
/// is one.
pub(crate) fn sub_block_len(input: &[u8]) -> Option<usize> {
    let header = u16::from_le_bytes([*input.first()?, *input.get(1)?]);
    parse_header(header).map(|header| 2 + header.payload_len)
}

/// The header of a compressed sub-block whose tokens take `len` bytes.
#[cfg(test)]
pub(crate) fn compressed_header(len: usize) -> [u8; 2] {
    (0xB000 | (len as u16 - 1)).to_le_bytes()
}

/// Decodes the sub-block at the start of `input` into `out`, filling it to 4 KiB with zeros.
/// Gives how many bytes of `input` it takes, with its header. A sub-block whose tokens are
/// damaged decodes to what they decoded to before the damage, then zeros: its header says
/// where the next sub-block starts, so it does not hide the ones after it.
///
/// The work is bounded by the sub-block's length, at most 4098 bytes, and its output, 4 KiB.
pub(crate) fn decode_sub_block(
    input: &[u8],
    out: &mut [u8; SUB_BLOCK_SIZE],
) -> Result<usize, Error> {
    decode_sub_block_start(input, out, SUB_BLOCK_SIZE)
}

/// Decodes the first `len` bytes of the sub-block at the start of `input` into `out`, as
/// [`decode_sub_block`] does, and a few more: the tokens are decoded up to the first that ends
/// past `len`. The bytes of `out` past that are not written, except that it is filled to `len`
/// with zeros. This tells whether a sub-block starts with a chunk header for the cost of the
/// header: the bytes before a chunk magic can be a sub-block's header by chance.
pub(crate) fn decode_sub_block_start(
    input: &[u8],
    out: &mut [u8; SUB_BLOCK_SIZE],
    len: usize,
) -> Result<usize, Error> {
    let limit = len.min(SUB_BLOCK_SIZE);
    let header = match input {
        [low, high, ..] => u16::from_le_bytes([*low, *high]),
        _ => return Err(Error::Truncated),
    };
    if header == 0 {
        return Err(Error::End);
    }
    let SubBlockHeader {
        encoding,
        payload_len,
    } = parse_header(header).ok_or(Error::BadHeader)?;
    let payload = input.get(2..2 + payload_len).ok_or(Error::Truncated)?;
    if encoding == Encoding::Stored {
        if payload_len != SUB_BLOCK_SIZE {
            return Err(Error::BadHeader);
        }
        out[..limit].copy_from_slice(&payload[..limit]);
        return Ok(2 + payload_len);
    }
    let decoded = decode_compressed(payload, out, limit).unwrap_or_else(|(_, decoded)| decoded);
    if decoded < limit {
        out[decoded..limit].fill(0);
    }
    Ok(2 + payload_len)
}

/// Decodes the tokens of a compressed sub-block into `out`, up to the first that ends past
/// `limit`: all of them when that is 4 KiB. Gives how many bytes they decode to, or what is
/// wrong with them and how many bytes decoded before that.
fn decode_compressed(
    payload: &[u8],
    out: &mut [u8; SUB_BLOCK_SIZE],
    limit: usize,
) -> Result<usize, (Error, usize)> {
    let mut at = 0usize;
    let mut pos = 0usize;
    while at < payload.len() && pos <= limit {
        let flags = payload[at];
        at += 1;
        // Eight literals, which most of the start of a sub-block is.
        if flags == 0 && at + 8 <= payload.len() && pos + 8 <= SUB_BLOCK_SIZE {
            out[pos..pos + 8].copy_from_slice(&payload[at..at + 8]);
            at += 8;
            pos += 8;
            continue;
        }
        for bit in 0..8 {
            if at >= payload.len() || pos > limit {
                break;
            }
            if flags >> bit & 1 == 0 {
                *out.get_mut(pos).ok_or((Error::Overflow, pos))? = payload[at];
                at += 1;
                pos += 1;
                continue;
            }
            let token = match payload.get(at..at + 2) {
                Some(&[low, high]) => u16::from_le_bytes([low, high]),
                _ => return Err((Error::Truncated, pos)),
            };
            at += 2;
            // The offset takes as many bits as the position before this token needs, at
            // least 4 and at most 12 (a position is below 4096).
            let offset_bits = (usize::BITS - pos.saturating_sub(1).leading_zeros()).clamp(4, 12);
            let length_bits = 16 - offset_bits;
            let length = usize::from(token & ((1 << length_bits) - 1)) + 3;
            let offset = usize::from(token >> length_bits) + 1;
            if offset > pos {
                return Err((Error::BadBackReference, pos));
            }
            if pos + length > SUB_BLOCK_SIZE {
                return Err((Error::Overflow, pos));
            }
            // Nothing past `limit` is wanted.
            let length = length.min(limit + 1 - pos);
            let from = pos - offset;
            if offset >= length && length <= 16 && pos + 16 <= SUB_BLOCK_SIZE {
                // Most are short: 16 bytes at once, of which those past `length` are written
                // over by what comes next, or with zeros at the end.
                let mut copied = [0u8; 16];
                copied.copy_from_slice(&out[from..from + 16]);
                out[pos..pos + 16].copy_from_slice(&copied);
            } else if offset >= length {
                out.copy_within(from..from + length, pos);
            } else if offset == 1 {
                let byte = out[from];
                out[pos..pos + length].fill(byte);
            } else {
                // The source overlaps what is written: byte by byte, it repeats.
                for i in pos..pos + length {
                    out[i] = out[i - offset];
                }
            }
            pos += length;
        }
    }
    Ok(pos)
}

/// Where the clusters of a volume are in the source: their size, and the offset of the first
/// one, modulo that size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Clusters {
    pub(crate) size: u32,
    pub(crate) phase: u32,
}

impl Clusters {
    /// The cluster sizes that NTFS compression allows, the most common first, each with each
    /// start at a 512-byte sector: 15 in all.
    pub(crate) fn all() -> impl Iterator<Item = Clusters> {
        CLUSTER_SIZES.into_iter().flat_map(|size| {
            (0..size)
                .step_by(512)
                .map(move |phase| Clusters { size, phase })
        })
    }

    /// Those of [`Clusters::all`] that have a boundary at `offset` in the source: one of each
    /// size.
    pub(crate) fn all_at(offset: u64) -> impl Iterator<Item = Clusters> {
        Clusters::all().filter(move |clusters| clusters.has_boundary_at(offset))
    }

    /// Whether a cluster starts at `offset` in the source.
    pub(crate) fn has_boundary_at(self, offset: u64) -> bool {
        self.next_boundary(offset) == offset
    }

    /// The size of a compression unit.
    pub(crate) fn unit_size(self) -> usize {
        self.size as usize * CLUSTERS_PER_UNIT
    }

    /// The first cluster boundary at or after `offset`.
    pub(crate) fn next_boundary(self, offset: u64) -> u64 {
        let size = u64::from(self.size);
        let into = (offset + size - u64::from(self.phase)) % size;
        if into == 0 {
            offset
        } else {
            offset + (size - into)
        }
    }
}

/// How the compression units of a file follow each other on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Units {
    pub(crate) clusters: Clusters,
    pub(crate) spacing: Spacing,
}

/// Where the next compression unit of a file starts, after one that was compressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Spacing {
    /// At the first cluster after the data of the unit and the header of zero that ends it, as
    /// ntfs-3g writes a file, and the Windows Event Log service its logs. When a unit's data
    /// fills its last cluster, ntfs-3g writes that header in a cluster of its own, and Windows
    /// may write none: `marker_on_boundary` says whether two zeros on the cluster boundary
    /// after such a unit are taken for its end marker or for the start of the next unit.
    Packed { marker_on_boundary: bool },
    /// 16 clusters after the start of the unit: each unit has the place that it would take
    /// uncompressed, and the clusters that it does not need are free, or hold other data.
    /// Windows lays out a file so when it is copied into a compressed folder, and often the
    /// space that a file gets when it grows. The first unit starts `before` bytes before the
    /// data decoded.
    Spread { before: u32 },
}

impl Units {
    /// The units to decode with when only a chunk's first compression unit is wanted, and the
    /// cluster size is not known: with 4 KiB clusters, whose first unit holds as much as the
    /// first unit of any other cluster size.
    pub(crate) const FIRST_UNIT: Units = Units {
        clusters: Clusters {
            size: 4096,
            phase: 0,
        },
        spacing: Spacing::Packed {
            marker_on_boundary: true,
        },
    };

    /// The ways that units, each right after the one before, can follow each other when one of
    /// them starts at `unit` in the source: each cluster size with the clusters at a boundary
    /// there, and each way of reading an end marker on a boundary.
    pub(crate) fn packed_at(unit: u64) -> impl Iterator<Item = Units> {
        Clusters::all_at(unit).flat_map(Units::packed)
    }

    /// Whether the units are 16 clusters apart.
    pub(crate) fn is_spread(self) -> bool {
        matches!(self.spacing, Spacing::Spread { .. })
    }

    /// Both ways of reading an end marker on a boundary, for units right after each other: the
    /// one that takes it for the marker first.
    pub(crate) fn packed(clusters: Clusters) -> [Units; 2] {
        [true, false].map(|marker_on_boundary| Units {
            clusters,
            spacing: Spacing::Packed { marker_on_boundary },
        })
    }

    /// Where the next compression unit starts in data that starts at `start` in the source,
    /// after the unit at `unit` (the first one, at 0, can start before the data), whose data
    /// ends at `at`. When the units are packed, that is at the next cluster boundary, past the
    /// header of zero that ends the unit when it was compressed and has one. `header` gives the
    /// 2 bytes of the data at a place, as a little-endian number. Also gives whether those zeros
    /// were on a cluster boundary, where they could be the start of the next unit instead.
    pub(crate) fn next_unit(
        self,
        start: u64,
        unit: usize,
        at: usize,
        compressed: bool,
        header: impl Fn(usize) -> Option<u16>,
    ) -> (usize, bool) {
        let marker_on_boundary = match self.spacing {
            Spacing::Packed { marker_on_boundary } => marker_on_boundary,
            Spacing::Spread { before } => {
                let before = if unit == 0 { before as usize } else { 0 };
                return (unit + self.clusters.unit_size() - before, false);
            }
        };
        let mut at = at;
        let mut ambiguous = false;
        if compressed && header(at) == Some(0) {
            let offset = start + at as u64;
            let on_boundary = self.clusters.has_boundary_at(offset);
            ambiguous = on_boundary;
            if !on_boundary || marker_on_boundary {
                at += 2;
            }
        }
        let next = (self.clusters.next_boundary(start + at as u64) - start) as usize;
        (next, ambiguous)
    }
}

/// How a compression unit lies in the data, from its sub-block headers alone: how
/// [`decode_units`] decodes it, and how a chunk put together from pieces walks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct UnitShape {
    pub(crate) kind: UnitKind,
    /// Where its sub-blocks that hold up end, and how many there are.
    pub(crate) end: usize,
    pub(crate) sub_blocks: usize,
    /// How far into the data telling this looked.
    pub(crate) looked: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitKind {
    /// LZNT1 sub-blocks, as many as wanted.
    Compressed,
    /// LZNT1 sub-blocks, then a header of zero at `end`: the rest of the unit is zeros.
    Ended,
    /// Not LZNT1: a unit after the first is then stored as it is, in 16 clusters.
    Stored,
    /// The data ends in a sub-block, or before a header.
    InputEnds,
}

/// The shape of the compression unit whose first sub-block is at `at` in data of `data_len`
/// bytes, of which `wanted` bytes are decoded: up to `wanted / 4096` sub-blocks. `header`
/// gives the 2 bytes at a place in the data, as a little-endian number. The first unit of a
/// chunk (`first`) started before the data, and may take as much of it as it needs; a unit
/// after it takes at most 15 clusters when it is compressed.
pub(crate) fn unit_shape(
    header: impl Fn(usize) -> Option<u16>,
    data_len: usize,
    at: usize,
    clusters: Clusters,
    wanted: usize,
    first: bool,
) -> UnitShape {
    let limit = if first {
        data_len
    } else {
        data_len.min(at + clusters.unit_size() - clusters.size as usize)
    };
    let mut end = at;
    let mut sub_blocks = 0;
    let shape = |kind, end, sub_blocks, looked: usize| UnitShape {
        kind,
        end,
        sub_blocks,
        looked: looked.min(data_len),
    };
    // A sub-block that does not fit in the data, or in 15 clusters, when the data goes on.
    let truncated = |end: usize, len: usize, sub_blocks| {
        let kind = if end + len > data_len {
            UnitKind::InputEnds
        } else {
            UnitKind::Stored
        };
        shape(kind, end, sub_blocks, end + len)
    };
    while sub_blocks * SUB_BLOCK_SIZE < wanted {
        let value = match header(end) {
            Some(value) if end + 2 <= limit => value,
            _ => return truncated(end, 2, sub_blocks),
        };
        if value == 0 {
            return if sub_blocks > 0 {
                shape(UnitKind::Ended, end, sub_blocks, end + 2)
            } else {
                shape(UnitKind::Stored, end, sub_blocks, end + 2)
            };
        }
        let Some(SubBlockHeader {
            encoding,
            payload_len: len,
        }) = parse_header(value)
        else {
            return shape(UnitKind::Stored, end, sub_blocks, end + 2);
        };
        if end + 2 + len > limit {
            return truncated(end, 2 + len, sub_blocks);
        }
        if encoding == Encoding::Stored && len != SUB_BLOCK_SIZE {
            return shape(UnitKind::Stored, end, sub_blocks, end + 2);
        }
        end += 2 + len;
        sub_blocks += 1;
    }
    shape(UnitKind::Compressed, end, sub_blocks, end)
}

/// The 2 bytes of `input` at `at`, as a little-endian number.
pub(crate) fn header_at(input: &[u8], at: usize) -> Option<u16> {
    let bytes = input.get(at..at.checked_add(2)?)?;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// What [`decode_units`] decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Decoded {
    /// How much of `out` it filled.
    pub(crate) len: usize,
    /// How many bytes of the input the units decoded take: where the data of the last one ends.
    pub(crate) input_len: usize,
    /// How many of them the first unit takes.
    pub(crate) first_unit_input_len: usize,
    /// How many bytes of the input decoding looked at: `input[..read_len]` decodes the same.
    pub(crate) read_len: usize,
    /// Whether a compression unit's data ended on a cluster boundary with two zeros there:
    /// they can be its end marker, in a cluster of its own, or the start of the next unit,
    /// stored as it is. `marker_on_boundary` said which they were taken to be.
    pub(crate) ambiguous: bool,
    /// How many bytes it decoded or copied: the work it did.
    pub(crate) work: usize,
    /// The compression units that it started to decode, in order. Past [`MAX_UNITS`] they are
    /// not kept.
    units: [DecodedUnit; MAX_UNITS],
    /// How many of `units` are set.
    unit_count: usize,
}

/// Where [`decode_units`] found a compression unit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DecodedUnit {
    /// Where it starts in the input: the first one at 0.
    pub(crate) start: usize,
    /// Where the data of the unit before it ends in the input.
    pub(crate) after: usize,
    /// Where it starts in the output.
    pub(crate) out: usize,
}

/// How many compression units a chunk is in, at most: 9 with 512-byte clusters.
pub(crate) const MAX_UNITS: usize = 10;

/// The bytes of the input that compression units were decoded from (see [`Decoded::data`]). It
/// holds no allocation: the scan makes one for each chunk that it decodes, and drops most of
/// those chunks as copies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct UnitData {
    /// Where each part starts and ends, in order. None is empty, and none overlaps another.
    ranges: [(usize, usize); MAX_UNITS],
    /// How many of `ranges` are set.
    count: usize,
}

impl UnitData {
    pub(crate) fn iter(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.ranges[..self.count]
            .iter()
            .map(|&(start, end)| start..end)
    }
}

impl Decoded {
    /// Each compression unit that was decoded.
    pub(crate) fn units(&self) -> &[DecodedUnit] {
        &self.units[..self.unit_count]
    }

    /// The bytes of the input that the units were decoded from, in order. What is between two
    /// units is in none of them: the end marker of the first and the rest of its last cluster,
    /// and the clusters that are free up to the second.
    pub(crate) fn data(&self) -> UnitData {
        let mut data = UnitData::default();
        let ends = self.units().iter().skip(1).map(|unit| unit.after);
        // In crafted data a unit can start before the data of the one before it ends. No byte
        // is given twice.
        let mut given = 0;
        for (unit, end) in self.units().iter().zip(ends.chain([self.input_len])) {
            let start = unit.start.max(given);
            if start < end {
                data.ranges[data.count] = (start, end);
                data.count += 1;
                given = end;
            }
        }
        data
    }

    /// The bytes of the input between the units, which hold none of their data.
    pub(crate) fn gaps(&self) -> impl Iterator<Item = Range<usize>> {
        self.units()
            .iter()
            .skip(1)
            .map(|unit| unit.after..unit.start)
    }

    fn add_unit(&mut self, unit: DecodedUnit) {
        if let Some(slot) = self.units.get_mut(self.unit_count) {
            *slot = unit;
            self.unit_count += 1;
        }
    }
}

/// The sub-blocks of the first compression unit that [`decode_units`] decodes, which are the
/// same whatever the clusters: the clusters only say how many of them the unit has. Kept between
/// decodes of one input into one `out`, each is decoded once, unless a decode with fewer of them
/// wrote over it in `out`.
#[derive(Debug, Default)]
pub(crate) struct Prefix {
    /// Where each sub-block decoded so far ends in the input.
    ends: Vec<usize>,
    /// Why there is no sub-block after them, if that is known, and how much of the input that
    /// took to tell.
    stop: Option<(Error, usize)>,
    /// How many of them `out` holds, as they decode.
    in_out: usize,
}

impl Prefix {
    /// Decodes the first `count` sub-blocks into `out`, those that it does not hold yet. Gives
    /// how many there are: fewer when [`Prefix::stop`] says why.
    fn fill(&mut self, input: &[u8], count: usize, out: &mut [u8], work: &mut usize) -> usize {
        let mut n = self.in_out.min(count);
        while n < count {
            if n == self.ends.len() && self.stop.is_some() {
                break;
            }
            let at = n.checked_sub(1).map_or(0, |last| self.ends[last]);
            match decode_sub_block_into(&input[at..], &mut out[n * SUB_BLOCK_SIZE..]) {
                Ok(taken) => {
                    *work += SUB_BLOCK_SIZE;
                    if n == self.ends.len() {
                        self.ends.push(at + taken);
                    }
                    n += 1;
                }
                Err(error) => {
                    self.stop = Some((error, looked_at(input, at, error)));
                    break;
                }
            }
        }
        self.in_out = n;
        n
    }
}

/// Decodes the sub-block at the start of `input` into `out`: straight into it when it has room
/// for 4 KiB, else its first bytes. Gives how many bytes of `input` it takes.
fn decode_sub_block_into(input: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    if let Some(out) = out.first_chunk_mut::<SUB_BLOCK_SIZE>() {
        return decode_sub_block(input, out);
    }
    let mut sub_block = [0u8; SUB_BLOCK_SIZE];
    let taken = decode_sub_block(input, &mut sub_block)?;
    out.copy_from_slice(&sub_block[..out.len()]);
    Ok(taken)
}

/// How far into `input` the decode of the sub-block at `at` that failed with `error` looked.
fn looked_at(input: &[u8], at: usize, error: Error) -> usize {
    let len = match error {
        Error::Truncated => sub_block_len(&input[at..]).unwrap_or(2),
        _ => 2,
    };
    (at + len).min(input.len())
}

/// Decodes the data of a file that NTFS compressed, from the start of the sub-block at
/// `input[0]` (at offset `start` in the source), into `out`, until `out` is full or the input
/// ends. That sub-block is the one at `out_in_unit` bytes into its compression unit, a multiple
/// of 4 KiB. The units are taken to follow each other as `units` says.
///
/// A unit after the first whose sub-block headers do not hold up, or that takes more than 15
/// clusters, is taken to be stored as it is. Decoding stops where the input ends, and where the
/// first unit's headers do not hold up: what decoded before that is kept.
///
/// `prefix` keeps the sub-blocks of the first unit between decodes of `input` into `out` with
/// other `units`: give each new input or `out` a new one.
///
/// Each unit takes at most 15 sub-blocks or 16 clusters of input, so the work is bounded by the
/// size of `out`.
pub(crate) fn decode_units(
    input: &[u8],
    start: u64,
    units: Units,
    out_in_unit: usize,
    prefix: &mut Prefix,
    out: &mut [u8],
) -> Decoded {
    let clusters = units.clusters;
    let unit_size = clusters.unit_size();
    let mut decoded = Decoded {
        len: 0,
        input_len: 0,
        first_unit_input_len: 0,
        read_len: 0,
        ambiguous: false,
        work: 0,
        units: [DecodedUnit::default(); MAX_UNITS],
        unit_count: 0,
    };
    decoded.add_unit(DecodedUnit::default());
    // The first unit: it started before the input, so it takes as much of it as it needs.
    let wanted = (unit_size - out_in_unit).min(out.len());
    let count = wanted.div_ceil(SUB_BLOCK_SIZE);
    let n = prefix.fill(input, count, &mut out[..wanted], &mut decoded.work);
    let mut at = n.checked_sub(1).map_or(0, |last| prefix.ends[last]);
    decoded.first_unit_input_len = at;
    decoded.read_len = at;
    if n < count {
        let (error, looked) = prefix.stop.unwrap_or((Error::Truncated, input.len()));
        decoded.read_len = looked;
        if error != Error::End {
            decoded.len = (n * SUB_BLOCK_SIZE).min(wanted);
            decoded.input_len = at;
            return decoded;
        }
        // The rest of the unit is zeros.
        out[n * SUB_BLOCK_SIZE..wanted].fill(0);
    }
    decoded.len = wanted;
    // Whether the unit before was compressed: then it can have an end marker.
    let mut compressed = true;
    let mut unit_start = 0;
    while decoded.len < out.len() {
        if compressed {
            decoded.read_len = decoded.read_len.max((at + 2).min(input.len()));
        }
        let (next, ambiguous) =
            units.next_unit(start, unit_start, at, compressed, |at| header_at(input, at));
        decoded.ambiguous |= ambiguous;
        if next >= input.len() {
            break;
        }
        let after = std::mem::replace(&mut at, next);
        unit_start = at;
        decoded.add_unit(DecodedUnit {
            start: at,
            after,
            out: decoded.len,
        });
        let wanted = unit_size.min(out.len() - decoded.len);
        let unit_out = &mut out[decoded.len..decoded.len + wanted];
        let mut looked = 0;
        let unit = decode_unit(
            &input[at..],
            clusters,
            unit_out,
            &mut decoded.work,
            &mut looked,
        );
        decoded.read_len = decoded.read_len.max(unit_start + looked);
        match unit {
            Ok(taken) => {
                at += taken;
                decoded.len += wanted;
                compressed = true;
            }
            // The input ends in the unit.
            Err(UnitError {
                decoded: len,
                taken,
                input_ends: true,
            }) => {
                decoded.len += len;
                at += taken;
                break;
            }
            // Stored as it is: 16 clusters.
            Err(_) => {
                let held = (input.len() - unit_start).min(wanted);
                unit_out[..held].copy_from_slice(&input[unit_start..unit_start + held]);
                decoded.work += held;
                decoded.len += held;
                decoded.read_len = decoded.read_len.max(unit_start + held);
                if held < wanted || decoded.len == out.len() {
                    at = unit_start + held;
                    break;
                }
                at = unit_start + unit_size;
                compressed = false;
            }
        }
    }
    decoded.input_len = at;
    decoded
}

/// Why [`decode_unit`] stopped.
struct UnitError {
    /// How much of `out` decoded before that.
    decoded: usize,
    /// From how many bytes of the input.
    taken: usize,
    /// Whether it is because a sub-block goes on past the end of the input.
    input_ends: bool,
}

/// Decodes the sub-blocks of a compression unit after the first, from the start of `input`,
/// into `out`, which is the part of the unit wanted, as [`unit_shape`] lays them out. Gives how
/// many bytes of `input` they take, and sets `looked` to how many it looked at.
fn decode_unit(
    input: &[u8],
    clusters: Clusters,
    out: &mut [u8],
    work: &mut usize,
    looked: &mut usize,
) -> Result<usize, UnitError> {
    let shape = unit_shape(
        |at| header_at(input, at),
        input.len(),
        0,
        clusters,
        out.len(),
        false,
    );
    *looked = shape.looked;
    if shape.kind == UnitKind::Stored {
        return Err(UnitError {
            decoded: 0,
            taken: 0,
            input_ends: false,
        });
    }
    // The headers of these hold up, and their tokens decode, damaged or not.
    let mut at = 0usize;
    let mut len = 0usize;
    for _ in 0..shape.sub_blocks {
        let Ok(taken) = decode_sub_block_into(&input[at..], &mut out[len..]) else {
            break;
        };
        let n = SUB_BLOCK_SIZE.min(out.len() - len);
        *work += n;
        at += taken;
        len += n;
    }
    match shape.kind {
        UnitKind::InputEnds => Err(UnitError {
            decoded: len,
            taken: at,
            input_ends: true,
        }),
        _ => {
            // The rest of the unit is zeros.
            out[len..].fill(0);
            Ok(at)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sub-block at the start of `input`, decoded, or what is wrong with it or with its
    /// tokens.
    fn decode(input: &[u8]) -> Result<(usize, Vec<u8>), Error> {
        let mut out = [0xAAu8; SUB_BLOCK_SIZE];
        let taken = decode_sub_block(input, &mut out)?;
        if let Some(SubBlockHeader {
            encoding: Encoding::Compressed,
            payload_len: len,
        }) = parse_header(u16::from_le_bytes([input[0], input[1]]))
        {
            decode_compressed(&input[2..2 + len], &mut [0; SUB_BLOCK_SIZE], SUB_BLOCK_SIZE)
                .map_err(|(damage, _)| damage)?;
        }
        Ok((taken, out.to_vec()))
    }

    /// A compressed sub-block with `payload` after its header.
    fn compressed(payload: &[u8]) -> Vec<u8> {
        [&compressed_header(payload.len())[..], payload].concat()
    }

    fn decode_units_once(input: &[u8], clusters: Clusters, out: &mut [u8]) -> Decoded {
        let units = Units {
            clusters,
            spacing: Spacing::Packed {
                marker_on_boundary: true,
            },
        };
        decode_units(input, 0, units, 0, &mut Prefix::default(), out)
    }

    #[test]
    fn the_data_of_a_unit_that_starts_inside_the_one_before_is_given_once() {
        // Crafted: with 512-byte clusters a unit is 8 KiB, and here both of its sub-blocks are
        // stored as they are, the first before the input and the second at its start. That is
        // 8196 bytes, so the next unit, 16 clusters after the start of this one, starts 4 bytes
        // before the data of this one ends. NTFS stores no unit so.
        let units = Units {
            clusters: Clusters {
                size: 512,
                phase: 0,
            },
            spacing: Spacing::Spread { before: 4098 },
        };
        let mut input = STORED_HEADER.to_le_bytes().to_vec();
        input.resize(2 + 3 * SUB_BLOCK_SIZE, b'A');
        let mut out = vec![0u8; 3 * SUB_BLOCK_SIZE];
        let mut prefix = Prefix::default();
        let decoded = decode_units(&input, 0, units, SUB_BLOCK_SIZE, &mut prefix, &mut out);
        let second = decoded.units()[1];
        assert_eq!((second.start, second.after), (4094, 4098));
        let data: Vec<Range<usize>> = decoded.data().iter().collect();
        assert_eq!(data, [0..4098, 4098..decoded.input_len]);
    }

    #[test]
    fn literals_and_a_back_reference_decode() {
        // "abc", then a back-reference of offset 3 and length 6 (3 + 3): "abcabc".
        let token: u16 = (2 << 12) | 3;
        let mut payload = vec![0b1000, b'a', b'b', b'c'];
        payload.extend_from_slice(&token.to_le_bytes());
        let (taken, out) = decode(&compressed(&payload)).unwrap();
        assert_eq!(taken, 2 + payload.len());
        assert_eq!(&out[..9], b"abcabcabc");
        assert!(out[9..].iter().all(|&b| b == 0));
    }

    #[test]
    fn the_offset_takes_more_bits_as_the_output_grows() {
        // 17 literals, then a back-reference: past 16 bytes the offset has 5 bits.
        let mut payload = vec![0, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7'];
        payload.extend_from_slice(&[0, b'8', b'9', b'a', b'b', b'c', b'd', b'e', b'f']);
        payload.extend_from_slice(&[0b10, b'g']);
        // Offset 17 (16 + 1), length 4 (1 + 3).
        let token: u16 = (16 << 11) | 1;
        payload.extend_from_slice(&token.to_le_bytes());
        let (_, out) = decode(&compressed(&payload)).unwrap();
        assert_eq!(&out[..21], b"0123456789abcdefg0123");
    }

    #[test]
    fn a_stored_sub_block_is_copied() {
        let mut block = STORED_HEADER.to_le_bytes().to_vec();
        block.extend((0..SUB_BLOCK_SIZE).map(|i| i as u8));
        let (taken, out) = decode(&block).unwrap();
        assert_eq!(taken, 2 + SUB_BLOCK_SIZE);
        assert_eq!(out, block[2..]);
    }

    #[test]
    fn damaged_sub_blocks_are_errors() {
        assert_eq!(decode(&[]), Err(Error::Truncated));
        assert_eq!(decode(&[0x00]), Err(Error::Truncated));
        assert_eq!(decode(&[0, 0, 1, 2]), Err(Error::End));
        // Bits 12 to 14 are not 0b011.
        assert_eq!(decode(&[0x05, 0xC0, 0, 1]), Err(Error::BadHeader));
        // A sub-block stored as it is that is not 4 KiB.
        let mut short = 0x3010u16.to_le_bytes().to_vec();
        short.extend_from_slice(&[7; 0x11]);
        assert_eq!(decode(&short), Err(Error::BadHeader));
        // Longer than the input.
        assert_eq!(decode(&compressed(&[0, 1, 2])[..4]), Err(Error::Truncated));
        // A back-reference first, and one past the start.
        assert_eq!(
            decode(&compressed(&[1, 0, 0])),
            Err(Error::BadBackReference)
        );
        let far: u16 = 4 << 12;
        let mut payload = vec![0b10, b'a'];
        payload.extend_from_slice(&far.to_le_bytes());
        assert_eq!(decode(&compressed(&payload)), Err(Error::BadBackReference));
        // A back-reference cut short.
        assert_eq!(decode(&compressed(&[0b10, b'a', 0])), Err(Error::Truncated));
    }

    #[test]
    fn output_past_4_kib_is_an_error() {
        // One literal, then a back-reference of offset 1: at position 1 the length has 12 bits.
        // Length 4096 (0xFFD + 3) goes past the end.
        let mut payload = vec![0b10, b'x'];
        payload.extend_from_slice(&0x0FFDu16.to_le_bytes());
        assert_eq!(decode(&compressed(&payload)), Err(Error::Overflow));
        // Length 4095 fills it, and a literal after that goes past it.
        let mut payload = vec![0b010, b'x'];
        payload.extend_from_slice(&0x0FFCu16.to_le_bytes());
        payload.push(b'y');
        assert_eq!(decode(&compressed(&payload)), Err(Error::Overflow));
        payload.pop();
        let (_, out) = decode(&compressed(&payload)).unwrap();
        assert!(out.iter().all(|&b| b == b'x'));
    }

    #[test]
    fn a_damaged_sub_block_keeps_what_it_decoded_and_the_next_one_decodes() {
        // "ab", then a back-reference before the start; then a whole sub-block.
        let mut input = compressed(&[0b100, b'a', b'b', 0xFF, 0xFF]);
        input.extend_from_slice(&compressed(&[0, b'c', b'd']));
        let mut out = [0xAAu8; SUB_BLOCK_SIZE];
        assert_eq!(decode_sub_block(&input, &mut out), Ok(7));
        assert_eq!(decode(&input), Err(Error::BadBackReference));
        assert_eq!(&out[..3], b"ab\0");
        assert!(out[2..].iter().all(|&b| b == 0));

        let clusters = Clusters {
            size: 512,
            phase: 0,
        };
        let mut unit = vec![0u8; 2 * SUB_BLOCK_SIZE];
        let decoded = decode_units_once(&input, clusters, &mut unit);
        assert_eq!(decoded.len, 2 * SUB_BLOCK_SIZE);
        assert_eq!(&unit[..2], b"ab");
        assert_eq!(&unit[SUB_BLOCK_SIZE..SUB_BLOCK_SIZE + 3], b"cd\0");
    }

    /// A compressed sub-block of 4 KiB of `byte`.
    fn run_of(byte: u8) -> Vec<u8> {
        compressed(&[0b10, byte, 0xFC, 0x0F])
    }

    #[test]
    fn a_unit_cut_short_by_the_end_of_the_input_keeps_what_decoded() {
        let clusters = Clusters {
            size: 512,
            phase: 0,
        };
        // A unit of two sub-blocks, its end marker, then a unit whose second sub-block the
        // input ends in.
        let mut input = [run_of(b'a'), run_of(b'b'), vec![0, 0]].concat();
        input.resize(512, 0);
        input.extend_from_slice(&run_of(b'c'));
        input.extend_from_slice(&compressed(&[0; 100])[..10]);
        let mut out = vec![0x55u8; 4 * SUB_BLOCK_SIZE];
        let decoded = decode_units_once(&input, clusters, &mut out);
        assert_eq!(decoded.len, 3 * SUB_BLOCK_SIZE);
        assert!(
            out[2 * SUB_BLOCK_SIZE..3 * SUB_BLOCK_SIZE]
                .iter()
                .all(|&b| b == b'c')
        );
    }

    #[test]
    fn next_boundary_respects_the_phase() {
        let clusters = Clusters {
            size: 4096,
            phase: 1536,
        };
        assert_eq!(clusters.next_boundary(1536), 1536);
        assert_eq!(clusters.next_boundary(1537), 1536 + 4096);
        assert_eq!(clusters.next_boundary(0), 1536);
        assert_eq!(Clusters::all().count(), 15);
    }

    #[test]
    fn a_unit_whose_sub_blocks_fill_15_clusters_and_go_on_is_not_where_the_input_ends() {
        // 4 KiB clusters: 15 sub-blocks take exactly the 15 clusters that a compressed unit
        // takes at most, and do not fill the unit. What follows is not a sub-block, and the
        // input goes on: the unit is stored as it is, the input does not end there.
        let clusters = Clusters {
            size: 4096,
            phase: 0,
        };
        let mut input = Vec::new();
        for _ in 0..14 {
            input.extend_from_slice(&STORED_HEADER.to_le_bytes());
            input.extend((0..SUB_BLOCK_SIZE).map(|i| (i * 7) as u8));
        }
        let mut payload = Vec::new();
        while payload.len() + 9 <= 4066 {
            payload.push(0);
            payload.extend_from_slice(b"literals");
        }
        payload.push(0);
        payload.resize(4066, b'x');
        input.extend_from_slice(&compressed(&payload));
        assert_eq!(input.len(), 15 * 4096);
        input.extend_from_slice(&[0xFF; 8192]);

        let mut out = vec![0u8; 16 * SUB_BLOCK_SIZE];
        let (mut work, mut looked) = (0, 0);
        let unit = decode_unit(&input, clusters, &mut out, &mut work, &mut looked);
        let Err(UnitError { input_ends, .. }) = unit else {
            panic!("the unit decoded");
        };
        assert!(!input_ends);
    }
}
