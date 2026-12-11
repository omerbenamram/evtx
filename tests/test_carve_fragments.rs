//! Chunks split across fragments of their file, put together by `CarvedEvtx` when their CRC32
//! proves how.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use evtx::carve::{CarveOptions, CarvedEvtx};
use evtx::{EvtxParser, ParserSettings};

mod fixtures;
use fixtures::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE, samples_dir};

fn sample(name: &str) -> Vec<u8> {
    std::fs::read(samples_dir().join(name)).unwrap()
}

/// Bytes that are not EVTX, the same each run.
fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}

/// Each record's JSON, by record ID. No record may come out twice.
fn json_by_id<T: Read + Seek>(parser: EvtxParser<T>) -> BTreeMap<u64, String> {
    let mut parser = parser.with_configuration(ParserSettings::new().num_threads(1));
    let mut out = BTreeMap::new();
    for record in parser.records_json() {
        let Ok(record) = record else { continue };
        assert!(
            out.insert(record.event_record_id, record.data).is_none(),
            "record {} came out twice",
            record.event_record_id
        );
    }
    out
}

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

fn chunk_of(log: &[u8], n: usize) -> &[u8] {
    &log[EVTX_FILE_HEADER_SIZE + n * EVTX_CHUNK_SIZE..][..EVTX_CHUNK_SIZE]
}

/// Where each record of `chunk` starts and ends.
fn records_in(chunk: &[u8]) -> Vec<Range<usize>> {
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let mut at = 512;
    let mut out = Vec::new();
    while at < free {
        let size = u32::from_le_bytes(chunk[at + 4..at + 8].try_into().unwrap()) as usize;
        out.push(at..at + size);
        at += size;
    }
    out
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
                    assert!(carved.chunks().nth(n).unwrap().reassembled, "{what}");
                    assert_eq!(
                        carved.chunk_fragments(n).unwrap(),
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
        carved.chunk_fragments(n).unwrap(),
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
    assert!(carved.chunks().next().unwrap().reassembled);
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
                carved.chunk_fragments(n).unwrap(),
                [
                    at[0]..at[0] + at_break as u64,
                    at[2]..at[2] + (free - at_break) as u64
                ]
            );
        } else {
            assert!(!carved.chunks().nth(n).unwrap().reassembled);
            assert_eq!(carved.chunk_fragments(n), None);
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
    assert!(carved.chunks().nth(n).unwrap().reassembled);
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
    assert!(!carved.chunks().next().unwrap().reassembled);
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
    let chunk = carved.chunks().nth(n).unwrap();
    assert!(chunk.reassembled, "{what}");
    assert_eq!(
        chunk.compressed.unwrap().cluster_size,
        Some(cluster as u32),
        "{what}"
    );
    let pieces = carved.chunk_fragments(n).unwrap();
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

/// A source that counts the bytes read from it.
struct Counting {
    inner: Cursor<Vec<u8>>,
    bytes: Rc<Cell<u64>>,
}

impl Read for Counting {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.bytes.set(self.bytes.get() + n as u64);
        Ok(n)
    }
}

impl Seek for Counting {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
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
    // budget of decoding lets it: 64 MiB, and 32 bytes for each byte of the source.
    let read = bytes.get();
    assert!(
        read <= 2 * len + (64 << 20) + 40 * len,
        "{read} bytes read of {len}"
    );
    assert!(elapsed.as_secs() < 120, "{elapsed:?}");
}
