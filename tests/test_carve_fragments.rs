//! Chunks split across fragments of their file, put together by `CarvedEvtx` when their CRC32
//! proves how.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Cursor;
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use evtx::EvtxParser;
use evtx::carve::{CarveOptions, CarvedChunk, CarvedEvtx, ChunkOrigin};

mod fixtures;
use fixtures::{Counting, chunk_of, json_by_id, noise, records_in, sample, samples_dir};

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

/// The places in the source that chunk `n` of `carved` was read from, in order.
fn extents(carved: &CarvedEvtx<Cursor<Vec<u8>>>, n: usize) -> Vec<Range<u64>> {
    match carved.chunk_origin(n) {
        Some(ChunkOrigin::Carved(chunk)) => chunk.extents.to_vec(),
        other => panic!("chunk {n} is not a carved chunk: {other:?}"),
    }
}

/// What proves the join of chunk `n` of `carved`.
fn joined_by(carved: &CarvedEvtx<Cursor<Vec<u8>>>, n: usize) -> Option<evtx::carve::JoinedBy> {
    match carved.chunk_origin(n) {
        Some(ChunkOrigin::Carved(chunk)) => chunk.joined_by,
        other => panic!("chunk {n} is not a carved chunk: {other:?}"),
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
                        joined_by(&carved, n),
                        Some(evtx::carve::JoinedBy::Crc32),
                        "{what}"
                    );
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
    assert_eq!(
        joined_by(&carved, n),
        Some(evtx::carve::JoinedBy::RecordChain)
    );
    // A chunk in one piece needs no join.
    assert!(
        (0..carved.chunk_offsets().len())
            .filter(|&other| !reassembled(&carved, other))
            .all(|other| joined_by(&carved, other).is_none())
    );
    // Its records alone prove it, which another piece could do as well: the piece is not
    // known to be its own, and the lone records in it are kept.
    let lone: Vec<u64> = carved
        .lone_records()
        .iter()
        .map(|record| record.event_record_id)
        .collect();
    let in_tail = records_in(chunk)
        .into_iter()
        .filter(|record| record.start >= at_break + 512)
        .count();
    assert!(lone.len() >= in_tail.saturating_sub(1), "{lone:?}");
    // So the records of the piece come out twice: in the chunk, and as lone records.
    let mut got: BTreeMap<u64, Vec<String>> = BTreeMap::new();
    let mut parser = EvtxParser::from_read_seek(carved)
        .unwrap()
        .with_configuration(evtx::ParserSettings::new().num_threads(1));
    for record in parser.records_json().flatten() {
        got.entry(record.event_record_id)
            .or_default()
            .push(record.data);
    }
    for (id, json) in chunk_records(&log, 0) {
        assert!(
            got.get(&id).is_some_and(|all| all.contains(&json)),
            "record {id}"
        );
    }
}

#[test]
fn a_chunk_without_crc32s_is_not_put_together_when_two_pieces_fit_its_records() {
    // Two pieces that go on with the head alike: the same records, with a value changed in a
    // record of one of them past the first, which shows where each piece is. The records' IDs,
    // sizes and places fit both, and no CRC32 tells them apart: neither is taken.
    let log = sample("Application_no_crc32.evtx");
    let chunk = chunk_of(&log, 0);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let at_break = 6 * 1024;
    let tail = &chunk[at_break..free];
    let record = records_in(chunk)
        .into_iter()
        .filter(|record| record.start > at_break + 512)
        .nth(3)
        .unwrap();
    let mut other = tail.to_vec();
    other[record.end - at_break - 16] ^= 0x20;
    let (image, at) = lay_out(&[(tail, 4096), (&chunk[..at_break], 4096), (&other, 4096)]);
    let carved = carve(image);
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&offset| offset == at[1])
        .unwrap();
    assert!(!reassembled(&carved, n));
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
}

#[test]
fn a_chunk_whose_records_end_at_the_largest_id_is_carved_without_a_panic() {
    // First and last record IDs of u64::MAX, and a first record with that ID: the walk over the
    // records stops there instead of counting past it, and nothing outside the header's range
    // is taken as one of its records. The chunk is cut short after that record, so it owns
    // none of the bytes after it: the records there are lone records.
    let log = sample("security.evtx");
    let mut chunk = chunk_of(&log, 0).to_vec();
    chunk[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
    chunk[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
    chunk[512 + 8..512 + 16].copy_from_slice(&u64::MAX.to_le_bytes());
    let (image, _) = lay_out(&[(&chunk, 4096)]);
    let carved = carve(image);
    let lone: Vec<u64> = carved
        .lone_records()
        .iter()
        .map(|record| record.event_record_id)
        .collect();
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    assert!(
        got.keys().all(|&id| id == u64::MAX || lone.contains(&id)),
        "{:?}",
        got.keys()
    );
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

#[test]
fn lone_records_after_the_break_of_a_cut_chunk_that_is_kept_are_kept() {
    // Chunk 0 cut short, whose bytes after the break are the records of chunk 1, whose first
    // cluster, with its header, is lost; the rest of chunk 0 is nowhere. The cut chunk is kept
    // with all of its 64 KiB, as the source holds them, but it owns only its records up to the
    // break: the records of chunk 1 after it are lone records.
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 0);
    let next = chunk_of(&log, 1);
    let at_break = 8 * 1024;
    let mut cut = chunk[..at_break].to_vec();
    cut.extend_from_slice(&next[4096..]);
    let (image, at) = lay_out(&[(&cut, 4096)]);
    let carved = carve(image);
    assert_eq!(carved.chunk_offsets(), [at[0]]);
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
    let found: Vec<u64> = carved
        .lone_records()
        .iter()
        .map(|record| record.event_record_id)
        .collect();
    assert_eq!(found, lone);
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
        let start = at;
        let mut stored = false;
        for _ in 0..unit / 4096 {
            let header = u16::from_le_bytes([image[at], image[at + 1]]);
            if header == 0 {
                break;
            }
            if header & 0x7000 != 0x3000 {
                stored = true;
                break;
            }
            at += 2 + usize::from(header & 0xFFF) + 1;
            if at + 2 > image.len() {
                return starts;
            }
        }
        if stored {
            at = start + unit;
            continue;
        }
        if image[at..at + 2] == [0, 0] {
            at += 2;
        }
        at = at.next_multiple_of(cluster);
    }
    starts
}

/// `samples/post-Security.evtx` compressed on a volume with `cluster`-byte clusters (see
/// `scripts/make_ntfs_compressed_fixture.sh`): its first chunk is full, and its second ends
/// 25080 bytes in.
fn compressed_log(cluster: usize) -> Vec<u8> {
    let name = format!("ntfs_compressed/post-Security_c{cluster}.bin");
    std::fs::read(samples_dir().join(name)).unwrap()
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

/// Carves the compressed log split at `at_break` (a cluster boundary) into two pieces `gap`
/// bytes apart, the second first when `second_first`, and checks that every record of the log
/// comes back, its first chunk put together from the two pieces.
fn check_compressed_split(cluster: usize, at_break: usize, gap: usize, second_first: bool) {
    let what = format!("{cluster} {at_break} {gap} {second_first}");
    let image = compressed_log(cluster);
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
    let data = (first_at + first_chunk_data(&image) as u64, 0);
    let n = carved
        .chunk_offsets()
        .iter()
        .position(|&offset| offset == data.0)
        .unwrap_or_else(|| panic!("{what}: the first chunk was not carved"));
    assert!(reassembled(&carved, n), "{what}");
    let Some(ChunkOrigin::Carved(CarvedChunk {
        compression: Some(compression),
        ..
    })) = carved.chunk_origin(n)
    else {
        panic!("{what}: the chunk is not compressed");
    };
    assert_eq!(compression.cluster_size, Some(cluster as u32), "{what}");
    let pieces = extents(&carved, n);
    assert_eq!(pieces.len(), 2, "{what}");
    assert_eq!(pieces[0], data.0..first_at + at_break as u64, "{what}");
    assert_eq!(pieces[1].start, second_at, "{what}");
    let got = json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    for n in 0..2 {
        for (id, json) in chunk_records(&log, n) {
            assert_eq!(got.get(&id), Some(&json), "{what}: record {id}");
        }
    }
}

#[test]
fn a_compressed_chunk_split_between_units_is_put_together() {
    for cluster in [512usize, 1024, 2048, 4096] {
        let image = compressed_log(cluster);
        let data = first_chunk_data(&image);
        // Each unit that starts in the first chunk's records, after its first.
        let starts: Vec<usize> = unit_starts(&image, cluster)
            .into_iter()
            .filter(|&start| start > data)
            .collect();
        let units_in_chunk = (64 * 1024 / (16 * cluster)).max(1);
        for &at_break in starts.iter().take(units_in_chunk).step_by(3) {
            for gap in [cluster, 1 << 20] {
                for second_first in [false, true] {
                    check_compressed_split(cluster, at_break, gap, second_first);
                }
            }
        }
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
                check_compressed_split(cluster, at_break, 64 * cluster, second_first);
            }
        }
    }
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
