//! Chunks split across fragments of their file, put together by `CarvedEvtx` when their CRC32
//! proves how.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Cursor;
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::time::Instant;

use evtx::EvtxParser;
use evtx::carve::{CarveOptions, CarvedChunk, CarvedEvtx, ChunkOrigin, Scan};

use crate::fixtures::{
    Counting, chunk_of, json_by_id, noise, records_in, sample, with_header_time,
};

/// The records of chunk `n` of `log`, by record ID.
fn chunk_records(log: &[u8], n: usize) -> BTreeMap<u64, String> {
    let chunk = chunk_of(log, n);
    let first = u64::from_le_bytes(chunk[24..32].try_into().unwrap());
    let last = u64::from_le_bytes(chunk[32..40].try_into().unwrap());
    json_by_id(EvtxParser::from_buffer(log.to_vec()).unwrap())
        .into_iter()
        .filter(|(id, _)| (first..=last).contains(id))
        .collect()
}

/// Chunk `n` of `carved`, which was carved from the source.
fn carved_chunk(carved: &CarvedEvtx<Cursor<Vec<u8>>>, n: usize) -> CarvedChunk<'_> {
    match carved.chunk_origin(n) {
        Some(ChunkOrigin::Carved(chunk)) => chunk,
        other => panic!("chunk {n} is not a carved chunk: {other:?}"),
    }
}

/// The places in the source that chunk `n` of `carved` was read from, in order.
fn extents(carved: &CarvedEvtx<Cursor<Vec<u8>>>, n: usize) -> Vec<Range<u64>> {
    let chunk = carved_chunk(carved, n);
    if chunk.compression.is_none() {
        assert_eq!(chunk.data_extents, chunk.extents);
    }
    chunk.extents.to_vec()
}

/// The cluster size of the volume that chunk `n` of `carved` was compressed on.
fn cluster_size(carved: &CarvedEvtx<Cursor<Vec<u8>>>, n: usize) -> Option<u32> {
    match carved_chunk(carved, n).compression {
        Some(compression) => compression.cluster_size,
        None => panic!("chunk {n} is not a compressed chunk"),
    }
}

/// Whether chunk `n` of `carved` was put together from more than one piece of the source.
fn reassembled(carved: &CarvedEvtx<Cursor<Vec<u8>>>, n: usize) -> bool {
    extents(carved, n).len() > 1
}

/// Carves `image`, and gives the carver, which has not been read yet.
fn carve(image: Vec<u8>) -> CarvedEvtx<Cursor<Vec<u8>>> {
    CarvedEvtx::new(Cursor::new(image)).unwrap()
}

/// The image laid out in pieces, each at least its gap after the one before, at a multiple of
/// 512 bytes: noise around them.
/// Gives the image and where each piece is.
fn lay_out(pieces: &[(&[u8], usize)]) -> (Vec<u8>, Vec<u64>) {
    let mut image = Vec::new();
    let mut at = Vec::new();
    for (n, &(piece, gap)) in pieces.iter().enumerate() {
        let gap = (image.len() + gap).next_multiple_of(512) - image.len();
        image.extend(noise(gap, n as u64 + 1));
        at.push(image.len() as u64);
        image.extend_from_slice(piece);
    }
    image.extend(noise(4096, 99));
    (image, at)
}

#[test]
fn a_raw_chunk_split_in_two_is_put_together() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let expected = chunk_records(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    for cluster in [512usize, 1024, 4096] {
        for clusters in [1usize, 5, 11] {
            let at_break = clusters * cluster;
            let (head, tail) = (&chunk[..at_break], &chunk[at_break..free]);
            for gap in [cluster, 37 * cluster, 2 << 20] {
                for tail_first in [false, true] {
                    let pieces: Vec<(&[u8], usize)> = if tail_first {
                        vec![(tail, 8 * cluster), (head, gap)]
                    } else {
                        vec![(head, 8 * cluster), (tail, gap)]
                    };
                    let (image, at) = lay_out(&pieces);
                    let (head_at, tail_at) = if tail_first {
                        (at[1], at[0])
                    } else {
                        (at[0], at[1])
                    };
                    let what = format!("{cluster} {at_break} {gap} {tail_first}");
                    let carved = carve(image);
                    let n = carved
                        .chunk_offsets()
                        .iter()
                        .position(|&offset| offset == head_at)
                        .unwrap_or_else(|| panic!("{what}: the head was not carved"));
                    assert!(reassembled(&carved, n), "{what}");
                    assert_eq!(
                        extents(&carved, n),
                        [
                            head_at..head_at + at_break as u64,
                            tail_at..tail_at + (free - at_break) as u64
                        ],
                        "{what}"
                    );
                    // The records of the tail were lone records: they come out once, in their
                    // chunk.
                    assert!(
                        carved
                            .lone_records()
                            .iter()
                            .all(|record| !expected.contains_key(&record.event_record_id)),
                        "{what}"
                    );
                    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
                    for (id, json) in &expected {
                        assert_eq!(got.get(id), Some(json), "{what}: record {id}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_raw_chunk_in_three_pieces_is_put_together() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 1);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let (a, b) = (3 * 4096, 9 * 4096);
    let (image, at) = lay_out(&[
        (&chunk[b..free], 4096),
        (&chunk[..a], 3 * 4096),
        (&chunk[a..b], 5 * 4096),
    ]);
    let carved = carve(image);
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&offset| offset == at[1])
        .unwrap();
    assert_eq!(
        extents(&carved, n),
        [
            at[1]..at[1] + a as u64,
            at[2]..at[2] + (b - a) as u64,
            at[0]..at[0] + (free - b) as u64
        ]
    );
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    for (id, json) in chunk_records(&log, 1) {
        assert_eq!(got.get(&id), Some(&json), "record {id}");
    }
}

#[test]
fn a_raw_chunk_cut_in_its_last_record_goes_on_up_to_the_next_chunk() {
    // No record follows the one that the break cuts: the next chunk of the log shows where
    // the piece that goes on with it ends.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let last = records_in(chunk).pop().unwrap();
    let at_break = (last.start + 24).next_multiple_of(512);
    assert!(at_break < last.end);
    let mut tail = chunk[at_break..].to_vec();
    tail.extend_from_slice(chunk_of(&log, 1));
    let (image, at) = lay_out(&[(&chunk[..at_break], 1024), (&tail, 64 * 1024)]);
    let carved = carve(image);
    assert_eq!(carved.chunk_offsets()[0], at[0]);
    assert!(reassembled(&carved, 0));
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    for n in 0..2 {
        for (id, json) in chunk_records(&log, n) {
            assert_eq!(got.get(&id), Some(&json), "record {id}");
        }
    }
}

#[test]
fn a_piece_that_fits_the_records_but_not_the_crc32_is_refused() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let at_break = 8 * 1024;
    // The same records, with a byte changed in the data of one past the break: the record
    // after the break is where it should be, with its record ID, and so is every other one.
    let records = records_in(chunk);
    let changed = records
        .iter()
        .find(|record| record.start > at_break + 4096)
        .unwrap();
    let mut decoy = chunk[at_break..free].to_vec();
    decoy[changed.start - at_break + 100] ^= 0x20;
    for real in [false, true] {
        let mut pieces: Vec<(&[u8], usize)> = vec![(&chunk[..at_break], 4096), (&decoy, 4096)];
        if real {
            pieces.push((&chunk[at_break..free], 8192));
        }
        let (image, at) = lay_out(&pieces);
        let carved = carve(image);
        let n = carved
            .chunk_offsets()
            .iter()
            .position(|&offset| offset == at[0])
            .unwrap();
        if real {
            assert_eq!(
                extents(&carved, n),
                [
                    at[0]..at[0] + at_break as u64,
                    at[2]..at[2] + (free - at_break) as u64
                ]
            );
        } else {
            assert!(!reassembled(&carved, n));
            assert_eq!(extents(&carved, n).len(), 1);
        }
    }
}

/// The first 8 KiB of a chunk, then `copies` copies of what follows the break, each cut 600
/// bytes after the one before, with another time in the header of its first whole record: no
/// join has the chunk's CRC32. Each copy that is tried leads to another break, where the longer
/// copies go on: 16 copies are all tried, and 48 are more ways than a search tries.
pub fn cut_chunk_among_cut_copies_of_its_rest(copies: usize) -> Vec<u8> {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let at_break = 8 * 1024;
    let changed = records_in(chunk)
        .into_iter()
        .find(|record| record.start >= at_break)
        .unwrap();
    let rests: Vec<Vec<u8>> = (1..=copies)
        .map(|n| {
            let mut rest = chunk[at_break..at_break + 2048 + n * 600].to_vec();
            rest[changed.start - at_break + 16] ^= 0x20;
            rest
        })
        .collect();
    let mut pieces: Vec<(&[u8], usize)> = vec![(&chunk[..at_break], 4096)];
    pieces.extend(rests.iter().map(|rest| (&rest[..], 4096)));
    lay_out(&pieces).0
}

#[test]
fn a_search_that_stops_at_its_attempt_limit_marks_the_cut_chunk() {
    // (copies, whether the search stops): with 16, every copy was tried and none goes on with
    // the chunk, so the search came to its end.
    for (copies, stops) in [(16, false), (48, true)] {
        let carved = carve(cut_chunk_among_cut_copies_of_its_rest(copies));
        // Either way the chunk is carved up to the break.
        assert_eq!(carved.chunk_offsets().len(), 1);
        assert_eq!(extents(&carved, 0).len(), 1, "{copies} copies");
        let chunk = carved_chunk(&carved, 0);
        assert_eq!(chunk.search_stopped, stops, "{copies} copies");
        assert_eq!(
            carved.searches_stopped(),
            u64::from(stops),
            "{copies} copies"
        );
    }
}

#[test]
fn a_chunk_without_crc32s_is_put_together_when_all_of_its_records_follow_each_other() {
    let log = sample("Application_no_crc32.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let at_break = 6 * 1024;
    let (image, at) = lay_out(&[(&chunk[at_break..free], 4096), (&chunk[..at_break], 4096)]);
    let carved = carve(image);
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&offset| offset == at[1])
        .unwrap();
    assert!(reassembled(&carved, n));
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    for (id, json) in chunk_records(&log, 0) {
        assert_eq!(got.get(&id), Some(&json), "record {id}");
    }
}

#[test]
fn a_chunk_cut_short_with_nothing_to_go_on_with_is_carved_as_before() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let options = || CarveOptions::new();
    let (image, _) = lay_out(&[(&chunk[..8192], 4096)]);
    let carved = CarvedEvtx::with_options(Cursor::new(image), options()).unwrap();
    assert_eq!(carved.chunk_offsets().len(), 1);
    assert!(!reassembled(&carved, 0));
    // The search found nothing, and it did not stop at a limit.
    assert_eq!(carved.searches_stopped(), 0);
}

#[test]
fn a_record_with_any_header_time_does_not_cut_its_chunk_short() {
    let log = sample("new-user-security.evtx");
    let expected = chunk_records(&log, 0);
    // The events CRC32 does not match, so the carver follows the chunk's records.
    let log = with_header_time(&log, 1, u64::MAX);
    let (image, at) = lay_out(&[(chunk_of(&log, 0), 4096)]);
    let carved = carve(image);
    assert_eq!(carved.chunk_offsets(), at);
    assert!(carved.lone_records().is_empty());
    assert_eq!(
        json_by_id(EvtxParser::from_read_seek(carved).unwrap()),
        expected
    );
}

#[test]
fn a_chunk_whose_records_end_at_the_largest_id_is_carved_without_a_panic() {
    // First and last record IDs of u64::MAX, and a first record with that ID, which the header
    // names as the last: the walk over the records stops there instead of counting past it, and
    // nothing outside the header's range is taken as one of its records.
    let log = sample("security.evtx");
    let mut chunk = chunk_of(&log, 0).to_vec();
    chunk[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
    chunk[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
    chunk[44..48].copy_from_slice(&512_u32.to_le_bytes());
    chunk[512 + 8..512 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
    let (image, _) = lay_out(&[(&chunk, 4096)]);
    let carved = carve(image);
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    assert!(got.keys().all(|&id| id == u64::MAX), "{:?}", got.keys());
}

/// Whether the chunk carved at `offset` was put together from pieces of the source.
fn reassembled_at(carved: &CarvedEvtx<Cursor<Vec<u8>>>, offset: u64) -> bool {
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&at| at == offset)
        .unwrap_or_else(|| panic!("no chunk was carved at {offset}"));
    reassembled(&carved, n)
}

#[test]
fn a_raw_chunk_cut_in_its_last_record_goes_on_up_to_a_next_chunk_that_is_cut_too() {
    // Both chunks are cut, and their record IDs follow each other: the next chunk still shows
    // where the first one goes on.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let last = records_in(chunk).pop().unwrap();
    let at_break = (last.start + 24).next_multiple_of(512);
    let mut tail = chunk[at_break..].to_vec();
    tail.extend_from_slice(&chunk_of(&log, 1)[..20 * 1024]);
    let (image, at) = lay_out(&[(&chunk[..at_break], 1024), (&tail, 64 * 1024)]);
    let carved = carve(image);
    assert!(reassembled_at(&carved, at[0]));
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    for (id, json) in chunk_records(&log, 0) {
        assert_eq!(got.get(&id), Some(&json), "record {id}");
    }
}

#[test]
fn places_off_the_chunk_s_sectors_do_not_hide_the_one_that_goes_on_with_it() {
    // Copies of the rest of the chunk that are not at a sector of it come first, more of them
    // than the places looked at for a record ID.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let at_break = 8 * 1024;
    let tail = &chunk[at_break..free];
    let mut image = noise(4096, 1);
    let head_at = image.len() as u64;
    image.extend_from_slice(&chunk[..at_break]);
    for n in 0..24 {
        image.resize(image.len().next_multiple_of(512) + 256, 0);
        image.extend_from_slice(tail);
        image.extend(noise(100, n));
    }
    image.resize(image.len().next_multiple_of(512), 0);
    let tail_at = image.len() as u64;
    image.extend_from_slice(tail);
    image.extend(noise(4096, 99));
    let carved = carve(image);
    assert!(reassembled_at(&carved, head_at));
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&at| at == head_at)
        .unwrap();
    assert_eq!(extents(&carved, n)[1].start, tail_at);
}

#[test]
fn copies_of_a_chunk_split_at_other_places_come_out_once() {
    // A log and its shadow copy, fragmented at other places: each copy of the chunk is put
    // together, or is cut with nothing to go on with, before or after the other.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let (a, b) = (6 * 1024, 11 * 1024);
    for (first, second) in [(a, b), (b, a)] {
        for second_whole in [true, false] {
            for second_first in [false, true] {
                let what = format!("{first} {second} {second_whole} {second_first}");
                let mut copy: Vec<(&[u8], usize)> = vec![(&chunk[..second], 4096)];
                if second_whole {
                    copy.push((&chunk[second..free], 3 * 4096));
                }
                let one = [(&chunk[..first], 4096), (&chunk[first..free], 5 * 4096)];
                let pieces: Vec<(&[u8], usize)> = if second_first {
                    copy.iter().chain(&one).copied().collect()
                } else {
                    one.iter().chain(&copy).copied().collect()
                };
                let (image, _) = lay_out(&pieces);
                let carved = carve(image);
                assert!(
                    (0..carved.chunk_offsets().len()).any(|n| reassembled(&carved, n)),
                    "{what}"
                );
                // No record comes out twice.
                let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
                for (id, json) in chunk_records(&log, 0) {
                    assert_eq!(got.get(&id), Some(&json), "{what}: record {id}");
                }
            }
        }
    }
}

#[test]
fn a_chunk_without_crc32s_put_together_and_found_whole_comes_out_once() {
    let log = sample("Application_no_crc32.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let at_break = 6 * 1024;
    let split = [(&chunk[at_break..free], 4096), (&chunk[..at_break], 4096)];
    for whole_first in [false, true] {
        let whole = [(chunk, 4096)];
        let pieces: Vec<(&[u8], usize)> = if whole_first {
            whole.iter().chain(&split).copied().collect()
        } else {
            split.iter().chain(&whole).copied().collect()
        };
        let (image, _) = lay_out(&pieces);
        // No record comes out twice.
        let got = json_by_id(EvtxParser::from_read_seek(carve(image)).unwrap());
        for (id, json) in chunk_records(&log, 0) {
            assert_eq!(got.get(&id), Some(&json), "{whole_first}: record {id}");
        }
    }
}

#[test]
fn a_damaged_copy_does_not_repeat_whole_records_after_a_bad_sector() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let mut damaged = chunk.to_vec();
    // This sector cuts record 10 and destroys the header of record 11.
    damaged[8192..8704].fill(0xee);
    for order in [[chunk, &damaged], [&damaged, chunk]] {
        let (image, at) = lay_out(&[(order[0], 4096), (order[1], 4096)]);
        let carved = carve(image);
        assert_eq!(
            carved.chunk_offsets(),
            &[at[usize::from(order[0] != chunk)]]
        );
        assert!(
            carved.lone_records().is_empty(),
            "{:?}",
            carved.lone_records()
        );
        assert_eq!(
            json_by_id(EvtxParser::from_read_seek(carved).unwrap()),
            chunk_records(&log, 0)
        );
    }
}

#[test]
fn an_out_of_sequence_record_in_a_cut_chunk_is_not_a_copy() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let mut different = chunk.to_vec();
    // Record 11 starts between sector boundaries. It still parses, but its ID
    // breaks the sequence and the rest of the chunk has a stale CRC.
    let at = records_in(chunk)[10].start;
    assert_ne!(at % 512, 0);
    different[at + 8..at + 16].copy_from_slice(&12u64.to_le_bytes());
    let (image, offsets) = lay_out(&[(chunk, 4096), (&different, 4096)]);
    for scan in [Scan::ChunksOnly, Scan::LoneRecords] {
        let carved =
            CarvedEvtx::with_options(Cursor::new(&image), CarveOptions::new().scan(scan)).unwrap();
        assert_eq!(carved.chunk_offsets(), offsets);
        let mut parser = EvtxParser::from_read_seek(carved).unwrap();
        let count = parser
            .records()
            .filter(|record| record.as_ref().unwrap().event_record_id == 12)
            .count();
        assert_eq!(count, 3);
    }
}

#[test]
fn lone_records_after_the_break_of_a_cut_copy_of_a_chunk_are_kept() {
    // A copy of chunk 0 cut short, whose bytes after the break are the records of chunk 1,
    // whose first cluster, with its header, is lost. The cut copy adds nothing to the whole
    // chunk 0, and is dropped: the records of chunk 1 after it are lone records.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let next = chunk_of(&log, 1);
    let at_break = 8 * 1024;
    let mut cut = chunk[..at_break].to_vec();
    cut.extend_from_slice(&next[4096..]);
    let (image, _) = lay_out(&[(chunk, 4096), (&cut, 4096)]);
    let carved = carve(image);
    assert_eq!(carved.chunk_offsets().len(), 1);
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    let lone: Vec<u64> = records_in(next)
        .into_iter()
        .filter(|record| record.start >= 4096)
        .map(|record| {
            u64::from_le_bytes(
                next[record.start + 8..record.start + 16]
                    .try_into()
                    .unwrap(),
            )
        })
        .collect();
    assert!(!lone.is_empty());
    for id in lone {
        assert!(got.contains_key(&id), "record {id}");
    }
}

/// Where the sub-blocks end that start at `start` in `image`, up to `most` of them: `None` for
/// the data of a unit stored as it is, which does not start with one.
fn sub_blocks_end(image: &[u8], start: usize, most: usize) -> Option<usize> {
    let mut at = start;
    for _ in 0..most {
        let header = match image.get(at..at + 2) {
            Some(header) => u16::from_le_bytes([header[0], header[1]]),
            None => break,
        };
        if header == 0 {
            break;
        }
        if header & 0x7000 != 0x3000 {
            return None;
        }
        at += 2 + usize::from(header & 0xFFF) + 1;
    }
    (at > start).then_some(at)
}

/// The places where the compression units of a log stored compressed as `image` start, from
/// its first cluster at offset 0, as ntfs-3g writes them: each unit's sub-blocks, its end
/// marker (in a cluster of its own when its data ends on a cluster boundary), the rest of that
/// cluster; or 16 clusters for a unit stored as it is.
fn unit_starts(image: &[u8], cluster: usize) -> Vec<usize> {
    let unit = 16 * cluster;
    let mut starts = Vec::new();
    let mut at = 0;
    while at + 2 <= image.len() {
        starts.push(at);
        let Some(end) = sub_blocks_end(image, at, unit / 4096) else {
            at += unit;
            continue;
        };
        if end + 2 > image.len() {
            break;
        }
        at = end;
        if image[at..at + 2] == [0, 0] {
            at += 2;
        }
        at = at.next_multiple_of(cluster);
    }
    starts
}

/// Where the data of the first chunk of a log is in its compressed `image`, whose units start at
/// `starts`: the sub-blocks of each unit, or 16 clusters for one stored as it is. The chunk is
/// from 4 KiB to 68 KiB in the log, and ends with the first sub-block of its last unit.
fn first_chunk_units(image: &[u8], cluster: usize, starts: &[usize]) -> Vec<Range<usize>> {
    let unit = 16 * cluster;
    let last = 64 * 1024 / unit;
    (0..=last)
        .map(|n| {
            let sub_blocks = if n == last { 1 } else { unit / 4096 };
            let end = sub_blocks_end(image, starts[n], sub_blocks);
            let start = if n == 0 {
                first_chunk_data(image)
            } else {
                starts[n]
            };
            start..end.unwrap_or(starts[n] + unit)
        })
        .collect()
}

/// `samples/post-Security.evtx` compressed on a volume with `cluster`-byte clusters (see
/// `scripts/make_ntfs_compressed_fixture.sh`): its first chunk is full, and its second ends
/// 25080 bytes in.
fn compressed_log(cluster: usize) -> Vec<u8> {
    sample(&format!("ntfs_compressed/post-Security_c{cluster}.bin"))
}

/// Where the data of the compressed chunk whose magic is the first in `image` starts.
fn first_chunk_data(image: &[u8]) -> usize {
    let magic = image
        .windows(8)
        .position(|bytes| bytes == b"ElfChnk\0")
        .unwrap();
    if image[magic - 2..magic] == [0xFF, 0x3F] {
        magic - 2
    } else {
        magic - 3
    }
}

/// `samples/post-Security.evtx` as Windows Server 2025 copied it into a compressed folder of a
/// volume with `cluster`-byte clusters: each compression unit starts 16 clusters after the one
/// before.
fn copied_log(cluster: usize) -> Vec<u8> {
    sample(&format!(
        "ntfs_compressed/windows_post-Security_c{cluster}.bin"
    ))
}

/// The places where the compression units of [`copied_log`] start.
fn copied_unit_starts(image: &[u8], cluster: usize) -> Vec<usize> {
    (0..image.len()).step_by(16 * cluster).collect()
}

/// Carves `image`, which holds `samples/post-Security.evtx` as a compressed volume has it, with
/// its first chunk in pieces. Gives the places of those pieces, the first of which starts where
/// the first chunk magic of the image is, and checks that every record of the log comes back.
fn pieces_of_first_chunk(image: Vec<u8>) -> Vec<Range<u64>> {
    let data = first_chunk_data(&image) as u64;
    let carved = carve(image);
    assert_eq!(carved.chunk_offsets()[0], data);
    let pieces = extents(&carved, 0);
    assert_eq!(pieces[0].start, data, "{pieces:?}");
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    let log = sample("post-Security.evtx");
    assert_eq!(got, json_by_id(EvtxParser::from_buffer(log).unwrap()));
    pieces
}

/// Carves `image`, which is `samples/post-Security.evtx` compressed on a volume with
/// `cluster`-byte clusters, its units at `starts`, split at `at_break` (a cluster boundary) into
/// two pieces `gap` bytes apart, the second first when `second_first`, and checks that every
/// record of the log comes back, its first chunk put together from the two pieces.
fn check_compressed_split(
    image: &[u8],
    cluster: usize,
    starts: &[usize],
    at_break: usize,
    gap: usize,
    second_first: bool,
) {
    let what = format!("{cluster} {at_break} {gap} {second_first}");
    let log = sample("post-Security.evtx");
    let (first, second) = image.split_at(at_break);
    let pieces: Vec<(&[u8], usize)> = if second_first {
        vec![(second, 4 * cluster), (first, gap)]
    } else {
        vec![(first, 4 * cluster), (second, gap)]
    };
    let (laid_out, at) = lay_out(&pieces);
    let (first_at, second_at) = if second_first {
        (at[1], at[0])
    } else {
        (at[0], at[1])
    };
    assert_eq!(first_at % cluster as u64, 0, "{what}");
    assert_eq!(second_at % cluster as u64, 0, "{what}");
    let carved = carve(laid_out);
    let data = first_at + first_chunk_data(image) as u64;
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&offset| offset == data)
        .unwrap_or_else(|| panic!("{what}: the first chunk was not carved"));
    assert!(reassembled(&carved, n), "{what}");
    assert_eq!(cluster_size(&carved, n), Some(cluster as u32), "{what}");
    let pieces = extents(&carved, n);
    assert_eq!(pieces.len(), 2, "{what}");
    assert_eq!(pieces[0], data..first_at + at_break as u64, "{what}");
    assert_eq!(pieces[1].start, second_at, "{what}");
    // The data of its units, and no more: the part of each unit on each side of the break.
    let sides = [(0..at_break, first_at), (at_break..image.len(), second_at)];
    let mut expected: Vec<Range<u64>> = Vec::new();
    for unit in first_chunk_units(image, cluster, starts) {
        for (side, at) in &sides {
            let (start, end) = (unit.start.max(side.start), unit.end.min(side.end));
            if start >= end {
                continue;
            }
            let part = at + (start - side.start) as u64..at + (end - side.start) as u64;
            // A unit stored as it is ends where the next one starts.
            match expected.last_mut() {
                Some(last) if last.end == part.start => last.end = part.end,
                _ => expected.push(part),
            }
        }
    }
    assert_eq!(carved_chunk(&carved, n).data_extents, expected, "{what}");
    // The records of a unit stored as it is are in the source as they are. They come out once,
    // as the chunk's.
    assert!(carved.lone_records().is_empty(), "{what}");
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    for n in 0..2 {
        for (id, json) in chunk_records(&log, n) {
            assert_eq!(got.get(&id), Some(&json), "{what}: record {id}");
        }
    }
}

#[test]
fn records_in_a_stored_sub_block_of_a_compressed_tail_come_out_once() {
    let log = sample("post-Security.evtx");
    let image = compressed_log(512);
    let starts = unit_starts(&image, 512);
    let (start, end) = (starts[2], starts[3]);
    // Store the first sub-block of the third 8 KiB unit as literals. Its whole
    // records are visible in the raw tail during the search for lone records.
    let next = sub_blocks_end(&image, start, 1).unwrap();
    let mut tail = vec![0xff, 0x3f];
    tail.extend_from_slice(&log[16_384..20_480]);
    tail.extend_from_slice(&image[next..end]);
    tail.resize(tail.len().next_multiple_of(512), 0);
    tail.extend_from_slice(&image[end..]);
    let (pieces, offsets) = lay_out(&[(&image[..start], 4096), (&tail, 4096)]);
    let carved = carve(pieces);
    assert!(reassembled(&carved, 0));
    assert_eq!(extents(&carved, 0)[1].start, offsets[1]);
    assert!(
        carved.lone_records().is_empty(),
        "{:?}",
        carved.lone_records()
    );
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    assert_eq!(got, json_by_id(EvtxParser::from_buffer(log).unwrap()));
}

#[test]
fn the_data_extents_of_a_compressed_chunk_leave_out_what_is_between_its_units() {
    for cluster in [512usize, 1024, 2048, 4096] {
        let packed = compressed_log(cluster);
        let copied = copied_log(cluster);
        for (image, starts) in [
            (&packed, unit_starts(&packed, cluster)),
            (&copied, copied_unit_starts(&copied, cluster)),
        ] {
            let units: Vec<Range<u64>> = first_chunk_units(image, cluster, &starts)
                .into_iter()
                .map(|unit| unit.start as u64..unit.end as u64)
                .collect();
            let carved = carve(image.clone());
            let chunk = carved_chunk(&carved, 0);
            assert_eq!(chunk.data_extents, units, "{cluster}");
            // Several ranges, and still not reassembled.
            assert!(!chunk.is_reassembled());
            let compressed_len = chunk.compression.unwrap().compressed_len;
            assert_eq!(chunk.offset + compressed_len, units.last().unwrap().end);
        }
    }
}

#[test]
fn a_lone_record_after_the_last_unit_of_a_compressed_chunk_cut_short_is_found() {
    // The source ends in the clusters that Windows left free after the second compression unit
    // of a chunk, and an older record is in them.
    let cluster = 1024;
    let size = 16 * cluster;
    let mut image = copied_log(cluster);
    image.truncate(2 * size);
    let end = sub_blocks_end(&image, size, size / 4096).unwrap();
    // The first record of another log, at a sector of the first free cluster.
    let log = sample("security.evtx");
    let record = &log[4096 + 512..];
    let len = u32::from_le_bytes(record[4..8].try_into().unwrap()) as usize;
    let at = end.next_multiple_of(cluster) + 512;
    image[at..at + len].copy_from_slice(&record[..len]);
    let carved = carve(image);
    let lone: Vec<u64> = carved.lone_records().iter().map(|r| r.offset).collect();
    assert_eq!(lone, [at as u64]);
}

#[test]
fn lone_records_after_the_break_of_a_compressed_chunk_are_found() {
    // The chunk is cut where one of its compression units starts, after a unit that shows the
    // cluster size, and the rest of it is gone. Records of another log follow, uncompressed:
    // where the next units of the chunk would be, they read as units stored as they are.
    let log = sample("sysmon.evtx");
    let other = &chunk_of(&log, 0)[512..];
    let records: Vec<usize> = records_in(chunk_of(&log, 0))
        .into_iter()
        .map(|record| record.start - 512)
        .collect();
    for cluster in [512usize, 1024, 2048] {
        let packed = compressed_log(cluster);
        let packed_starts = unit_starts(&packed, cluster);
        let copied = copied_log(cluster);
        let copied_starts = copied_unit_starts(&copied, cluster);
        let last = 64 * 1024 / (16 * cluster);
        for (image, starts) in [(packed, packed_starts), (copied, copied_starts)] {
            for &at_break in &starts[2..=last] {
                let carved = carve([&image[..at_break], other].concat());
                assert_eq!(cluster_size(&carved, 0), Some(cluster as u32));
                let lone: Vec<usize> = carved
                    .lone_records()
                    .iter()
                    .map(|record| record.offset as usize - at_break)
                    .collect();
                assert_eq!(lone, records, "{cluster}-byte clusters, cut at {at_break}");
            }
        }
    }
}

#[test]
fn a_compressed_chunk_split_between_units_is_put_together() {
    for cluster in [512usize, 1024, 2048, 4096] {
        let image = compressed_log(cluster);
        let data = first_chunk_data(&image);
        let starts = unit_starts(&image, cluster);
        // Each unit that starts in the first chunk's records, after its first.
        let breaks = starts.iter().filter(|&&start| start > data);
        let units_in_chunk = (64 * 1024 / (16 * cluster)).max(1);
        for &at_break in breaks.take(units_in_chunk).step_by(3) {
            for gap in [cluster, 1 << 20] {
                for second_first in [false, true] {
                    check_compressed_split(&image, cluster, &starts, at_break, gap, second_first);
                }
            }
        }
    }
}

/// The record IDs of the chunk in `windows_grown_c4096.bin` and `windows_grown_c512.bin`.
const GROWN_LOG_IDS: RangeInclusive<u64> = 2502..=2648;

/// The texts of the records `ids` of a log that the Event Log service of Windows Server 2025
/// wrote to a compressed folder (see `scripts/windows/make-compressed-volume.ps1`). Each must be
/// there, with the number that the script gave it.
fn service_log_texts(got: &BTreeMap<u64, String>, ids: RangeInclusive<u64>) -> Vec<String> {
    ids.map(|id| {
        let json: serde_json::Value = serde_json::from_str(&got[&id]).unwrap();
        let text = json["Event"]["EventData"]["Data"]["#text"].as_str();
        let text = text.unwrap().to_string();
        assert!(text.starts_with(&format!("Event number {id} of")), "{text}");
        text
    })
    .collect()
}

#[test]
fn a_log_that_grew_on_windows_is_put_together() {
    // Windows gave the log more space each time that it grew: seven clusters of the volume, then
    // one from another place that goes on with the chunk. What follows the first piece there is
    // another chunk of the log, whose records have the same sizes at the same places, so the
    // break is inside record 2639, and the rest of that record can be taken from the wrong
    // chunk.
    let carved = carve(sample("ntfs_compressed/windows_grown_c4096.bin"));
    assert!(reassembled(&carved, 0));
    assert_eq!(extents(&carved, 0), [1254..24_576, 28_672..29_936]);
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    let texts = service_log_texts(&got, GROWN_LOG_IDS);
    // As Windows exports it.
    let text = &texts[(2639 - GROWN_LOG_IDS.start()) as usize];
    assert!(text.ends_with("6d9d7f30-7c6a-4b74-bf95-1dcb3c163d6f"));
}

#[test]
fn a_log_that_grew_on_windows_with_small_clusters_is_put_together() {
    // With 512-byte clusters, the chunk is in nine compression units. Here the data of its first
    // one ends in its 7th cluster and the second one starts at the 9th, where the log grew. Each
    // one after that starts 16 clusters after the one before. Neither way of laying out units
    // gives the place of the second one: its records do.
    let carved = carve(sample("ntfs_compressed/windows_grown_c512.bin"));
    assert_eq!(carved.chunk_offsets(), [1294]);
    assert!(reassembled(&carved, 0));
    assert_eq!(cluster_size(&carved, 0), Some(512));
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    assert_eq!(got.len(), 147);
    service_log_texts(&got, GROWN_LOG_IDS);
}

#[test]
fn a_record_that_another_chunk_ends_does_not_show_where_the_units_are() {
    // With 512-byte clusters, the first compression unit of a chunk holds its first 4 KiB. When
    // this log grew, Windows wrote that unit of this chunk at a new place and left the other
    // eight where they were: they come first here, 16 clusters apart. What follows the first
    // unit is a unit of another chunk of the log, whose records have the same sizes at the same
    // places. It ends record 155, which starts in the first unit, as the chunk's own second unit
    // would: with it the records go on past the first unit, yet the units after that one are
    // not there.
    let carved = carve(sample("ntfs_compressed/windows_grown_moved_c512.bin"));
    assert_eq!(carved.chunk_offsets(), [58_659, 62_166]);
    assert_eq!(extents(&carved, 1), [62_166..69_120, 0..58_659]);
    assert_eq!(cluster_size(&carved, 1), Some(512));
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    // The chunk's records, and the five that the first 4 KiB of the next chunk hold.
    let ids: Vec<u64> = got.keys().copied().collect();
    assert_eq!(ids, (150..=301).collect::<Vec<_>>());
    let texts = service_log_texts(&got, 150..=301);
    // As Windows exports it.
    assert!(texts[155 - 150].ends_with("00f6919c-7753-4af4-a149-987903d8ceb0"));
}

#[test]
fn a_record_that_another_chunk_ends_with_nothing_after_it_does_not_show_where_the_units_are() {
    // As in the test before this one, with a unit whose records end where it ends the record
    // that starts in the first unit, as the last chunk of a log has: no record follows that
    // record. The unit is stored as it is, right after the data of the first unit, where the
    // units of a log that was not copied follow each other. The chunk's own units are 16
    // clusters apart, at another place.
    let cluster = 512;
    let size = 16 * cluster;
    let log = sample("post-Security.evtx");
    let image = copied_log(cluster);
    // The record that goes on from the first unit of the log into its second, which is 4 KiB
    // less into its first chunk.
    let records = records_in(chunk_of(&log, 0));
    let record = records.into_iter().find(|record| record.end + 4096 > size);
    let record = record.unwrap();
    assert!(record.start + 4096 < size);
    let mut other = log[size..2 * size].to_vec();
    other[record.end + 4096 - size..].fill(0);
    let first_unit_end = unit_starts(&image[..size], cluster)[1];
    let mut laid_out = image[..first_unit_end].to_vec();
    laid_out.extend(other);
    laid_out.resize(laid_out.len() + 64 * cluster, 0);
    let rest_at = laid_out.len() as u64;
    laid_out.extend_from_slice(&image[size..]);
    let pieces = pieces_of_first_chunk(laid_out);
    assert_eq!(pieces.len(), 2, "{pieces:?}");
    // The first piece ends where the second unit would start, 16 clusters after the first.
    assert_eq!(pieces[0].end, size as u64);
    assert_eq!(pieces[1].start, rest_at);
}

#[test]
fn a_chunk_cut_after_a_record_that_ends_past_the_first_unit_is_put_together() {
    // The other case of a record that starts in the first unit and ends past it: here its end
    // is the chunk's own, in the first cluster of the second unit, where that unit is taken to
    // be. The break is after that cluster, in the next record, and the clusters after it are
    // free.
    let cluster = 512;
    let mut image = copied_log(cluster);
    let at_break = 17 * cluster;
    let rest = image.split_off(at_break);
    image.resize(at_break + 64 * cluster, 0);
    let rest_at = image.len() as u64;
    image.extend(rest);
    let pieces = pieces_of_first_chunk(image);
    assert_eq!(pieces.len(), 2, "{pieces:?}");
    assert_eq!(pieces[0].end, at_break as u64);
    assert_eq!(pieces[1].start, rest_at);
}

#[test]
fn a_break_in_the_unit_where_a_record_that_another_chunk_ends_starts_is_found() {
    // The second unit of the chunk is cut after five clusters, in the record that goes on into
    // the third unit, and the clusters after the break are free. Where the third unit would be
    // is a unit of another chunk, stored as it is, whose records have the same sizes at the
    // same places: it ends that record, and the record after it has another record ID.
    let cluster = 512;
    let size = 16 * cluster;
    let log = sample("post-Security.evtx");
    let image = copied_log(cluster);
    // The first record that starts in the third unit of the log, which is 4 KiB less into its
    // first chunk.
    let records = records_in(chunk_of(&log, 0));
    let in_third = |record: &Range<usize>| record.start + 4096 >= 2 * size;
    let record = records.into_iter().find(in_third).unwrap();
    let mut other = log[2 * size..3 * size].to_vec();
    let id = record.start + 4096 - 2 * size + 8;
    other[id..id + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    let at_break = size + 5 * cluster;
    let mut laid_out = image[..at_break].to_vec();
    laid_out.resize(2 * size, 0);
    laid_out.extend(other);
    laid_out.resize(laid_out.len() + 64 * cluster, 0);
    let rest_at = laid_out.len() as u64;
    laid_out.extend_from_slice(&image[at_break..]);
    let pieces = pieces_of_first_chunk(laid_out);
    assert_eq!(pieces.len(), 2, "{pieces:?}");
    assert_eq!(pieces[0].end, at_break as u64);
    assert_eq!(pieces[1].start, rest_at);
}

/// `pieces` one after the other, each padded to a multiple of `align` bytes and with 64 free
/// clusters of 512 bytes after it. Gives the image and where each piece is.
fn with_free_clusters_after(pieces: &[&[u8]], align: usize) -> (Vec<u8>, Vec<u64>) {
    let mut image = Vec::new();
    let mut at = Vec::new();
    for piece in pieces {
        at.push(image.len() as u64);
        image.extend_from_slice(piece);
        image.resize(image.len().next_multiple_of(align) + 64 * 512, 0);
    }
    (image, at)
}

#[test]
fn a_chunk_in_three_pieces_that_each_start_with_a_unit_is_put_together() {
    // A log that grew on a Windows volume with 512-byte clusters: the chunk's first compression
    // unit, its last one and those between them are in three places. The units between them go
    // on with the first one nearly up to the end of the chunk, but do not prove it: many ways of
    // going on after a break inside the first unit are left then, more than the search tries.
    let cluster = 512;
    let size = 16 * cluster;
    let image = copied_log(cluster);
    // The first 4 KiB of the ninth unit end the chunk.
    let last = 8 * size;
    let (laid_out, at) =
        with_free_clusters_after(&[&image[..size], &image[last..], &image[size..last]], 1);
    let pieces = pieces_of_first_chunk(laid_out);
    assert_eq!(pieces.len(), 3, "{pieces:?}");
    assert_eq!(pieces[0].end, size as u64);
    assert_eq!(pieces[1], at[2]..at[2] + (last - size) as u64);
    assert_eq!(pieces[2].start, at[1]);
}

#[test]
fn a_chunk_cut_inside_a_unit_and_then_between_units_is_put_together() {
    // The first chunk of a log on a Windows volume with 512-byte clusters, in four places: it
    // breaks one cluster into its third compression unit, after its fourth unit and after its
    // eighth. The piece after the first break starts inside a unit, and the ways of going on
    // there are of the kind that takes many tries. Each piece after it starts with a unit: the
    // search follows those first from the second break too, where it came by another way.
    let cluster = 512;
    let size = 16 * cluster;
    let image = copied_log(cluster);
    let at_break = 2 * size + cluster;
    // The first piece, then the others from the last one back, each from a multiple of 16
    // clusters.
    let (laid_out, at) = with_free_clusters_after(
        &[
            &image[..at_break],
            &image[8 * size..],
            &image[4 * size..8 * size],
            &image[at_break..4 * size],
        ],
        size,
    );
    let pieces = pieces_of_first_chunk(laid_out);
    assert_eq!(pieces.len(), 4, "{pieces:?}");
    assert_eq!(pieces[0].end, at_break as u64);
    let starts: Vec<u64> = pieces[1..].iter().map(|piece| piece.start).collect();
    assert_eq!(starts, [at[3], at[2], at[1]]);
}

#[test]
fn a_chunk_is_put_together_from_up_to_eight_pieces() {
    // The nine compression units that hold the first chunk, the last with the rest of the log,
    // each in a place of its own, the last one first. With the first two in one piece the chunk
    // is in eight pieces.
    let cluster = 512;
    let size = 16 * cluster;
    let image = copied_log(cluster);
    for (units_in_first, whole) in [(2, true), (1, false)] {
        let mut pieces = vec![&image[..units_in_first * size]];
        pieces.extend((units_in_first..8).map(|unit| &image[unit * size..][..size]));
        pieces.push(&image[8 * size..]);
        pieces.reverse();
        let (laid_out, _) = with_free_clusters_after(&pieces, 1);
        let carved = carve(laid_out);
        let n = carved.chunk_offsets().len() - 1;
        assert_eq!(reassembled(&carved, n), whole, "{} pieces", pieces.len());
        if whole {
            assert_eq!(extents(&carved, n).len(), 8);
        }
    }
}

#[test]
fn the_rest_of_a_cut_chunk_is_found_between_the_units_of_another_log() {
    // The log of `a_log_that_grew_on_windows_is_put_together`, with the cluster that goes on
    // with its chunk among the clusters that Windows left free between two compression units of
    // a log that it copied: after the first 0x6000 bytes of that log, and before its 0x10000.
    let grown = sample("ntfs_compressed/windows_grown_c4096.bin");
    let (first, rest) = grown.split_at(28_672);
    let mut copied = copied_log(4096);
    copied[0x8000..0x9000].copy_from_slice(rest);
    let rest_at = first.len() as u64 + 0x8000;
    let carved = carve([first, &copied[..]].concat());
    assert!(reassembled(&carved, 0));
    assert_eq!(extents(&carved, 0), [1254..24_576, rest_at..rest_at + 1264]);
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    service_log_texts(&got, GROWN_LOG_IDS);
    // And every record of the log that was copied.
    let copied = json_by_id(EvtxParser::from_buffer(sample("post-Security.evtx")).unwrap());
    for (id, json) in copied {
        assert_eq!(got.get(&id), Some(&json), "record {id}");
    }
}

#[test]
fn a_compressed_chunk_split_inside_a_unit_is_put_together() {
    for cluster in [512usize, 1024, 2048, 4096] {
        let image = compressed_log(cluster);
        let data = first_chunk_data(&image);
        let starts = unit_starts(&image, cluster);
        // The unit whose first 4 KiB end the first chunk, where the next chunk starts.
        let units_in_chunk = (64 * 1024 / (16 * cluster)).max(1);
        let last = starts
            .iter()
            .copied()
            .filter(|&start| start > data)
            .nth(units_in_chunk - 1)
            .unwrap();
        // A cluster boundary inside each of a few units of the first chunk, past its first
        // sub-block.
        let mut breaks = Vec::new();
        for pair in starts.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            let inside = (start.max(data + 4100) + 1).next_multiple_of(cluster);
            if inside < end && start < last {
                breaks.push(inside);
            }
        }
        assert!(!breaks.is_empty(), "{cluster}");
        for &at_break in breaks.iter().step_by(3) {
            for second_first in [false, true] {
                let gap = 64 * cluster;
                check_compressed_split(&image, cluster, &starts, at_break, gap, second_first);
            }
        }
    }
}

#[test]
fn a_chunk_of_units_16_clusters_apart_split_inside_a_unit_is_put_together() {
    // A cluster boundary in the data of the third and of the fourth unit of the first chunk.
    for cluster in [512usize, 1024] {
        let image = copied_log(cluster);
        let starts = copied_unit_starts(&image, cluster);
        for unit in [2, 3] {
            for clusters_in in 1..=3 {
                let at_break = (unit * 16 + clusters_in) * cluster;
                for second_first in [false, true] {
                    let gap = 64 * cluster;
                    check_compressed_split(&image, cluster, &starts, at_break, gap, second_first);
                }
            }
        }
    }
}

#[test]
fn a_compressed_chunk_split_inside_a_unit_stored_as_it_is_is_put_together() {
    let log = sample("post-Security.evtx");
    for cluster in [512usize, 1024, 2048] {
        let image = compressed_log(cluster);
        let starts = unit_starts(&image, cluster);
        let size = 16 * cluster;
        // The second unit as NTFS stores one that does not get smaller: its 16 clusters of
        // the log, as they are.
        let mut stored = image[..starts[1]].to_vec();
        stored.extend_from_slice(&log[size..2 * size]);
        stored.extend_from_slice(&image[starts[2]..]);
        let starts = unit_starts(&stored, cluster);
        // The bytes of that unit before the break are the chunk's, and the records in them
        // show that: the break is not looked for only where the unit starts.
        for clusters_in in [1, 8, 13] {
            let at_break = starts[1] + clusters_in * cluster;
            for second_first in [false, true] {
                let gap = 64 * cluster;
                check_compressed_split(&stored, cluster, &starts, at_break, gap, second_first);
            }
        }
    }
}

#[test]
fn zeros_where_a_unit_was_do_not_use_up_the_search() {
    // As in a log that grew on a volume with 1 KiB clusters: the third unit of the chunk is at
    // another place, and where the units before it lead there are zeros, which read as a unit
    // stored as it is. The record that goes on into it does not hold up, so a break inside it
    // makes no chunk. Trying each one, for each unit that could come after, took 125 tries
    // of the 64 that a chunk gets, before the unit after the moved one was looked for.
    let cluster = 1024;
    let size = 16 * cluster;
    let mut image = copied_log(cluster);
    let moved = image[2 * size..3 * size].to_vec();
    image[2 * size..3 * size].fill(0);
    image.resize(image.len().next_multiple_of(cluster) + 64 * cluster, 0);
    let moved_at = image.len();
    image.extend(moved);
    let pieces = pieces_of_first_chunk(image);
    assert_eq!(pieces.len(), 3, "{pieces:?}");
    assert_eq!(pieces[0].end, 2 * size as u64);
    assert_eq!(pieces[1], moved_at as u64..(moved_at + size) as u64);
    assert_eq!(pieces[2].start, 3 * size as u64);
}

#[test]
fn a_unit_before_a_raw_chunk_before_the_first_compressed_chunk_goes_on_with_it() {
    // The rest of a compressed chunk at 1 MiB, a raw chunk whose CRC32 matches at 2 MiB, and
    // the start of the compressed chunk, the first one found, at 3 MiB: all in one block of the
    // scan. The places where a unit could start are looked at from the start of the source.
    let cluster = 1024;
    let image = compressed_log(cluster);
    let data = first_chunk_data(&image);
    let at_break = unit_starts(&image, cluster)
        .into_iter()
        .filter(|&start| start > data)
        .nth(1)
        .unwrap();
    // The rest of the first chunk, up to the sub-block where the second one starts.
    let second = image
        .windows(8)
        .enumerate()
        .filter(|(_, bytes)| *bytes == b"ElfChnk\0")
        .nth(1)
        .unwrap()
        .0;
    let second_data = if image[second - 2..second] == [0xFF, 0x3F] {
        second - 2
    } else {
        second - 3
    };
    let log = sample("security.evtx");
    let mut laid_out = noise(1 << 20, 1);
    laid_out.extend_from_slice(&image[at_break..second_data]);
    laid_out.extend(noise((2 << 20) - laid_out.len(), 2));
    laid_out.extend_from_slice(chunk_of(&log, 0));
    laid_out.extend(noise((3 << 20) - laid_out.len(), 3));
    laid_out.extend_from_slice(&image[..at_break]);
    laid_out.extend(noise(4096, 4));
    let carved = carve(laid_out);
    let start = (3 << 20) + data as u64;
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&offset| offset == start)
        .unwrap();
    assert!(reassembled(&carved, n));
    assert_eq!(extents(&carved, n)[1].start, 1 << 20);
}

#[test]
fn thousands_of_cut_chunks_with_pieces_that_almost_fit_stay_fast() {
    // Cut chunks, each a little different, and for each record after the break many pieces
    // that fit the records but not the CRC32, raw and compressed.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let at_break = 4096;
    let records = records_in(chunk);
    let last_whole = records
        .iter()
        .rfind(|record| record.end <= at_break)
        .unwrap();
    let mut image = Vec::new();
    for n in 0..1500u32 {
        let mut head = chunk[..at_break].to_vec();
        // Another chunk each time, whose records still follow each other.
        head[last_whole.end - 30..last_whole.end - 26].copy_from_slice(&n.to_le_bytes());
        image.extend_from_slice(&head);
    }
    for n in 0..1500u32 {
        let mut decoy = chunk[at_break..free].to_vec();
        decoy[20_000] ^= n as u8 | 1;
        image.extend_from_slice(&decoy);
        image.resize(image.len().next_multiple_of(512), 0);
    }
    let compressed = compressed_log(512);
    let data = first_chunk_data(&compressed);
    let starts: Vec<usize> = unit_starts(&compressed, 512)
        .into_iter()
        .filter(|&start| start > data)
        .collect();
    let (first, second) = compressed.split_at(starts[2]);
    for n in 0..300u32 {
        image.resize(image.len().next_multiple_of(512), 0);
        let mut first = first.to_vec();
        first[data + 600] ^= n as u8 | 1;
        image.extend_from_slice(&first);
    }
    for n in 0..300u32 {
        image.resize(image.len().next_multiple_of(512), 0);
        let mut second = second.to_vec();
        second[100 + n as usize % 50] ^= 1;
        image.extend_from_slice(&second);
    }
    let len = image.len() as u64;
    let started = Instant::now();
    let bytes = Rc::new(Cell::new(0));
    let source = Counting {
        inner: Cursor::new(image),
        bytes: Rc::clone(&bytes),
    };
    let carved = CarvedEvtx::new(source).unwrap();
    let elapsed = started.elapsed();
    assert!(carved.chunk_offsets().len() > 1000);
    // The scan reads the source once, and putting chunks together reads at most what the
    // budget of decoding lets it: 64 MiB, and 40 bytes for each byte of the source.
    let read = bytes.get();
    assert!(
        read <= 2 * len + (64 << 20) + 40 * len,
        "{read} bytes read of {len}"
    );
    assert!(elapsed.as_secs() < 120, "{elapsed:?}");
}
