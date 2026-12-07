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
//! in 9 of them. The next unit starts at the first cluster after the data of the one before,
//! when the file is not fragmented, as NTFS usually writes it. Neither the cluster size nor
//! where the clusters start in the source is known, so each of the 15 ways (see
//! [`Clusters::all`]) is tried until the chunk's events CRC32 matches. The way that worked last
//! is tried first.

use super::looks_like_a_chunk;
use super::lznt1::{self, Clusters, SUB_BLOCK_SIZE};
use crate::checksum_ieee;
use crate::evtx_chunk::{EVTX_CHUNK_HEADER_SIZE, EvtxChunkHeader};
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::{EVTX_RECORD_HEADER_SIZE, EVTX_RECORD_MAGIC};
use crate::utils::bytes;

/// How much of the source a compressed chunk can take, at most: 64 KiB in sub-blocks of 4098
/// bytes, less than a cluster of unused space after each of up to 9 compression units, and
/// compression units stored as they are, which take as much as they hold.
pub(super) const MAX_INPUT_LEN: usize = 80 * 1024;
/// Where in its compression unit a chunk starts: after the 4 KiB file header.
const CHUNK_IN_UNIT: usize = 4096;

/// How a chunk found in NTFS-compressed data is decoded again from the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Layout {
    /// The clusters that the source was found to have.
    pub(super) clusters: Clusters,
    /// How many bytes of the chunk are decoded.
    pub(super) decoded_len: usize,
    /// How many bytes of the source that takes, from the chunk's offset.
    pub(super) input_len: usize,
}

impl Layout {
    /// Decodes the chunk from `input`, which starts at `start` in the source, into `chunk`.
    pub(super) fn decode(&self, input: &[u8], start: u64, chunk: &mut [u8]) {
        let decoded = lznt1::decode_units(
            input,
            start,
            self.clusters,
            CHUNK_IN_UNIT,
            &mut chunk[..self.decoded_len],
        );
        chunk[decoded.len..].fill(0);
    }
}

/// How far before a chunk magic the LZNT1 sub-block that holds it starts, if the (up to 3)
/// bytes `before` it are the start of one. Only these magics are decoded: the test costs
/// nothing next to the search.
pub(super) fn sub_block_before(before: &[u8]) -> Option<usize> {
    match before {
        // A compressed sub-block with a flag byte of 8 literals.
        [_, high, 0] if high & 0xF0 == 0xB0 => Some(3),
        // A sub-block stored as it is.
        [.., low, high] if u16::from_le_bytes([*low, *high]) == lznt1::STORED_HEADER => Some(2),
        _ => None,
    }
}

/// Decodes the chunk whose first sub-block starts at `input[0]`, at `start` in the source,
/// into `chunk`, if it is one. Tries `preferred` first, and sets it to the clusters that
/// worked when the chunk's events CRC32 shows that they did.
///
/// Gives the chunk's header, how much of it to keep, and how to decode it again. What is kept
/// is the part that the chunk's records show to be decoded right. When the events CRC32
/// matches, that is up to the end of the compression unit that holds the end of the records,
/// with the slack after them in that unit. When it does not (the chunk is damaged, or its file
/// is fragmented, or it was being written), it is up to the end of the unit that holds the end
/// of the last whole record with an ID in the chunk's range, less a record cut short there. The
/// rest is zeros: decoded with the wrong clusters, or from where a fragmented file goes on
/// elsewhere, it would be another chunk's data, or another file's.
pub(super) fn decode_chunk(
    input: &[u8],
    start: u64,
    preferred: &mut Option<Clusters>,
    chunk: &mut [u8],
) -> Option<(EvtxChunkHeader, usize, Layout)> {
    // The chunk header is in the first sub-block, which decodes the same with any clusters.
    let first: &mut [u8; SUB_BLOCK_SIZE] = (&mut chunk[..SUB_BLOCK_SIZE]).try_into().ok()?;
    lznt1::decode_sub_block(input, first).ok()?;
    let header = looks_like_a_chunk(&chunk[..])?;
    let records_end = header.free_space_offset as usize;

    // The most bytes of whole records, where the last of them ends, and with which clusters.
    let mut best: Option<(usize, usize, Clusters)> = None;
    let candidates = preferred
        .iter()
        .copied()
        .chain(Clusters::all().filter(|clusters| Some(*clusters) != *preferred));
    // What is in `chunk`: how it was decoded.
    let mut last = None;
    for clusters in candidates {
        let wanted = unit_end(clusters, records_end);
        let decoded =
            lznt1::decode_units(input, start, clusters, CHUNK_IN_UNIT, &mut chunk[..wanted]);
        last = Some((clusters, wanted, decoded));
        let records = &chunk[..decoded.len];
        if records.len() >= records_end
            && checksum_ieee(&records[EVTX_CHUNK_HEADER_SIZE..records_end])
                == header.events_checksum
        {
            // Records within the first 4 KiB decode the same with any clusters.
            if records_end > SUB_BLOCK_SIZE {
                *preferred = Some(clusters);
            }
            best = Some((usize::MAX, records_end, clusters));
            break;
        }
        let (whole_bytes, verified_to) = whole_records(records, &header);
        if best.is_none_or(|(most, _, _)| whole_bytes > most) {
            best = Some((whole_bytes, verified_to, clusters));
        }
    }
    let (whole_bytes, verified_to, clusters) = best?;
    let crc32_matches = whole_bytes == usize::MAX;
    log::debug!(
        "carving: chunk in NTFS-compressed data at offset {start}: {clusters:?}, records \
         verified to {verified_to} of {records_end}"
    );
    // What is kept: at least the first compression unit, which is the one with the header.
    let decoded_len = unit_end(clusters, verified_to.max(EVTX_CHUNK_HEADER_SIZE));
    let decoded = match last {
        Some(last) if last.0 == clusters && last.1 == decoded_len => last.2,
        _ => lznt1::decode_units(
            input,
            start,
            clusters,
            CHUNK_IN_UNIT,
            &mut chunk[..decoded_len],
        ),
    };
    chunk[decoded.len..].fill(0);
    let layout = Layout {
        clusters,
        decoded_len,
        input_len: decoded.input_len,
    };
    let held = if crc32_matches {
        decoded.len
    } else {
        before_cut_record(&chunk[..decoded.len], verified_to)
    };
    Some((header, held, layout))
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

/// Where the compression unit that holds the chunk's byte before `offset` ends in the chunk.
fn unit_end(clusters: Clusters, offset: usize) -> usize {
    let unit = clusters.unit_size();
    let in_file = CHUNK_IN_UNIT + offset.max(1);
    (in_file.div_ceil(unit) * unit - CHUNK_IN_UNIT).min(EVTX_CHUNK_SIZE)
}

/// How many bytes of the chunk's live records are whole records, and where the last of them
/// ends: each has its magic, its size at both ends and an ID in the chunk's range. A damaged
/// record does not end the search: the next record magic is looked for after it.
fn whole_records(chunk: &[u8], header: &EvtxChunkHeader) -> (usize, usize) {
    let end = (header.free_space_offset as usize).min(chunk.len());
    let ids = header.first_event_record_id..=header.last_event_record_id;
    let finder = memchr::memmem::Finder::new(EVTX_RECORD_MAGIC);
    let mut whole_bytes = 0;
    let mut verified = EVTX_CHUNK_HEADER_SIZE;
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    while at < end {
        let Some(found) = finder.find(&chunk[at..end]) else {
            break;
        };
        at += found;
        let size = bytes::read_u32_le(chunk, at + 4).map_or(0, |size| size as usize);
        let record_end = at.saturating_add(size);
        let whole = size >= EVTX_RECORD_HEADER_SIZE + 4
            && record_end <= end
            && bytes::read_u32_le(chunk, record_end - 4) == Some(size as u32)
            && bytes::read_u64_le(chunk, at + 8).is_some_and(|id| ids.contains(&id));
        if whole {
            whole_bytes += size;
            at = record_end;
            verified = record_end;
        } else {
            at += 1;
        }
    }
    (whole_bytes, verified)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Cursor;

    use super::super::{CHUNK_MAGIC, CarvedEvtx};
    use super::*;
    use crate::evtx_parser::EVTX_FILE_HEADER_SIZE;
    use crate::{EvtxParser, ParserSettings};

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
        for (image, cluster_size, phase) in COMPRESSED {
            let carved = carve(image.to_vec());
            assert_eq!(carved.chunk_offsets().len(), 2, "{cluster_size}");
            for (n, &offset) in carved.chunk_offsets().iter().enumerate() {
                let compressed = carved.compressed_chunk(n).unwrap();
                assert_eq!(compressed.offset, offset);
                assert_eq!(compressed.cluster_size, cluster_size);
                let (layout, _) = carved.compressed[n].unwrap();
                assert_eq!(layout.clusters.phase, phase);
                // Compressed, it is much smaller than 64 KiB.
                assert!(compressed.compressed_len < 24 * 1024, "{compressed:?}");
                assert!(image[offset as usize + 3..].starts_with(CHUNK_MAGIC));
            }
            assert_eq!(carved.compressed_chunk(2), None);
            let parser = EvtxParser::from_read_seek(carved).unwrap();
            assert_eq!(records(parser), expected, "{cluster_size}");
        }
    }

    #[test]
    fn the_decoded_chunks_are_those_of_the_log() {
        // The first chunk fills its 64 KiB: with 4 KiB clusters its last 4 KiB are in the next
        // compression unit, and with 512-byte clusters it takes 9.
        for (image, cluster_size, _) in COMPRESSED {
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

    use std::io::{Read, Seek, SeekFrom};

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
        assert!((0..26).all(|n| carved.compressed_chunk(n).is_none()));
        assert_eq!(
            carved.compressed_chunk(26).unwrap().offset,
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
                carved.compressed_chunk(0).unwrap().cluster_size,
                cluster_size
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
        let mut state = 0x2545F4914F6CDD1Du64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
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
            let header = 0xB000u16 | (len as u16 - 1);
            let mut case = header.to_le_bytes().to_vec();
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
        assert!(carved.compressed_chunk(0).is_some());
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
}
