//! Where a carved chunk's bytes are in the source, and reading them from there.

use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::sync::OnceLock;

use super::compressed::Layout;
use super::lznt1::{Prefix, SUB_BLOCK_SIZE, UnitData};
use crate::evtx_parser::EVTX_CHUNK_SIZE;

/// Where a carved chunk's bytes are in the source: the pieces of it whose bytes, one after the
/// other, are the chunk's as they are, or its LZNT1 data when it was compressed. A chunk that
/// the source holds in one place is one piece; a chunk put together from pieces of a fragmented
/// file is more (see [`super::fragments`]).
#[derive(Debug, Clone)]
pub(super) struct Stored {
    /// Never empty, and none of them is.
    extents: Vec<Range<u64>>,
    /// How its LZNT1 data decodes, when it was compressed.
    compressed: Option<Compressed>,
    /// [`Stored::data_extents`] of a compressed chunk, once it is asked for: the scan makes a
    /// `Stored` for each chunk that it decodes, and drops most of them as copies.
    data_extents: OnceLock<Vec<Range<u64>>>,
}

/// How a compressed chunk decodes, and from what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Compressed {
    pub(super) layout: Layout,
    /// Which bytes of its extents, taken one after the other, `layout` decodes it from.
    pub(super) data: UnitData,
}

impl Stored {
    /// A chunk stored as it is in `extents`, or as LZNT1 data when it is `compressed`. `None`
    /// when an extent is empty, or there is none, or, for LZNT1 data whose clusters are known,
    /// an extent after the first does not start at a cluster boundary of the first: the data
    /// decodes by where its clusters are, from where the first starts.
    pub(super) fn new(extents: Vec<Range<u64>>, compressed: Option<Compressed>) -> Option<Stored> {
        let offset = extents.first()?.start;
        if extents.iter().any(|extent| extent.is_empty()) {
            return None;
        }
        let layout = compressed.as_ref().map(|compressed| compressed.layout);
        if let Some(units) = layout.and_then(|layout| layout.units) {
            let cluster = u64::from(units.clusters.size);
            let mut at = 0u64;
            for extent in &extents {
                // Where the data would be if the pieces followed each other.
                let expected = offset + at;
                if extent.start % cluster != expected % cluster {
                    return None;
                }
                at += extent.end - extent.start;
            }
        }
        Some(Stored {
            extents,
            compressed,
            data_extents: OnceLock::new(),
        })
    }

    /// A chunk that the source holds in one place: `len` bytes from `offset`.
    pub(super) fn whole(offset: u64, len: usize, compressed: Option<Compressed>) -> Stored {
        Stored {
            extents: vec![offset..offset + len.max(1) as u64],
            compressed,
            data_extents: OnceLock::new(),
        }
    }

    /// Where it starts in the source.
    pub(super) fn offset(&self) -> u64 {
        self.extents[0].start
    }

    pub(super) fn extents(&self) -> &[Range<u64>] {
        &self.extents
    }

    /// Where the bytes are that it was read or decoded from, without what is between them:
    /// ranges that touch are one.
    pub(super) fn data_extents(&self) -> &[Range<u64>] {
        let Some(compressed) = &self.compressed else {
            return &self.extents;
        };
        self.data_extents.get_or_init(|| {
            let mut found: Vec<Range<u64>> = Vec::new();
            let data = compressed.data.iter();
            for piece in data.flat_map(|data| pieces(&self.extents, data)) {
                match found.last_mut() {
                    Some(last) if last.end == piece.start => last.end = piece.end,
                    _ => found.push(piece),
                }
            }
            found
        })
    }

    /// How its LZNT1 data decodes, when it was compressed.
    pub(super) fn layout(&self) -> Option<Layout> {
        self.compressed.map(|compressed| compressed.layout)
    }

    /// Whether the source holds it as it is, in one place: its records are bytes of the source.
    pub(super) fn is_plain(&self) -> bool {
        self.compressed.is_none() && self.extents.len() == 1
    }

    /// Reads bytes `range` of the chunk, of which the first `held` are its own and the rest
    /// zeros, into `out`, straight from the source. For a chunk stored as it is.
    pub(super) fn read_raw<R: Read + Seek>(
        &self,
        source: &mut R,
        held: usize,
        range: Range<usize>,
        out: &mut [u8],
    ) -> io::Result<()> {
        let mut filled = 0;
        for piece in pieces(&self.extents, range.start..range.end.min(held)) {
            let len = (piece.end - piece.start) as usize;
            source.seek(SeekFrom::Start(piece.start))?;
            source.read_exact(&mut out[filled..filled + len])?;
            filled += len;
        }
        out[filled..range.len()].fill(0);
        Ok(())
    }

    /// Reads the chunk's first `len` bytes, of which the first `held` are its own and the rest
    /// zeros, into `chunk[..len]`: decoded when it was compressed, its first sub-block alone
    /// when `len` is no more than 4 KiB. `input` is a buffer for its LZNT1 data. `chunk` must
    /// have room for 4 KiB, and for what the chunk decodes to when `len` is more.
    pub(super) fn materialize<R: Read + Seek>(
        &self,
        source: &mut R,
        held: usize,
        len: usize,
        input: &mut Vec<u8>,
        chunk: &mut [u8],
    ) -> io::Result<()> {
        let len = len.min(EVTX_CHUNK_SIZE);
        let Some(layout) = self.layout() else {
            return self.read_raw(source, held, 0..len, &mut chunk[..len]);
        };
        let mut layout = if len <= SUB_BLOCK_SIZE {
            layout.first_sub_block()
        } else {
            layout
        };
        self.read_raw(source, usize::MAX, 0..layout.read_len, {
            input.resize(layout.read_len, 0);
            input
        })?;
        let wanted = layout.decoded_len.max(SUB_BLOCK_SIZE).min(chunk.len());
        layout.decode(
            input,
            self.offset(),
            &mut Prefix::default(),
            &mut chunk[..wanted],
        );
        let kept = held.min(wanted);
        chunk[kept..wanted].fill(0);
        if len > wanted {
            chunk[wanted..len].fill(0);
        }
        Ok(())
    }
}

/// Where bytes `range` of `extents`, taken one after the other, are in the source: a piece for
/// each extent that holds some of them.
fn pieces(extents: &[Range<u64>], range: Range<usize>) -> impl Iterator<Item = Range<u64>> {
    let (from, to) = (range.start as u64, range.end as u64);
    extents
        .iter()
        .scan(0, |at, extent| {
            let start = *at;
            *at += extent.end - extent.start;
            Some((start, extent))
        })
        .map(move |(start, extent)| {
            extent.start + from.saturating_sub(start)
                ..extent.end.min(extent.start + to.saturating_sub(start))
        })
        .filter(|piece| !piece.is_empty())
}
