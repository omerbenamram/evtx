//! A carve on more than one thread finds what a carve on one thread finds, also when what it
//! finds straddles a place where the work is split: the blocks that the source is read and
//! scanned in (every 8 MiB), and the batches of chunks in NTFS-compressed data that the workers
//! decode ahead of the scan.

use evtx::carve::{CarveOptions, ChunkOrigin};

mod fixtures;
use fixtures::{carve_everywhere, chunk_of, noise, records_in, sample};

const MIB: usize = 1 << 20;

fn put(image: &mut [u8], at: usize, bytes: &[u8]) {
    image[at..at + bytes.len()].copy_from_slice(bytes);
}

/// Where the manifest of `binary` starts, and its size as its header says.
fn manifest_in(binary: &[u8]) -> (usize, usize) {
    let at = binary.windows(4).position(|w| w == b"CRIM").unwrap();
    let size = u32::from_le_bytes(binary[at + 4..at + 8].try_into().unwrap()) as usize;
    (at, size)
}

#[test]
fn what_straddles_a_split_of_the_work_is_found_on_any_thread_count() {
    // Each thing straddles the end of a block of its own: 8, 16, 24, 32 and 40 MiB.
    let block = |n: usize| n * 8 * MIB;
    let mut image = noise(block(5) + 2 * MIB, 7);
    // A raw chunk whose magic straddles the end of a block.
    let security = sample("security.evtx");
    let raw = [block(1) - 5];
    put(&mut image, raw[0], chunk_of(&security, 0));
    // Logs that NTFS compressed, at a sector: the first one's data straddles the end of a
    // block, and the second one's ends right after it.
    let compressed = [
        (
            block(2) - 8192,
            sample("ntfs_compressed/post-Security_c512.bin"),
        ),
        (
            block(2) + 64 * 1024,
            sample("ntfs_compressed/issue_201_c4096.bin"),
        ),
    ];
    for (at, log) in &compressed {
        put(&mut image, *at, log);
    }
    // A lone record that straddles the end of a block, from a chunk of a log whose other
    // chunks are carved for its template.
    let chunk = chunk_of(&security, 2);
    let record = records_in(chunk)[4].clone();
    let lone = block(4) - 10;
    put(&mut image, lone, &chunk[record]);
    // A template manifest that straddles the end of a block.
    let dll = sample("dlls/adtschema.dll");
    let (manifest_at, manifest_size) = manifest_in(&dll);
    let manifest = block(5) - 100;
    put(
        &mut image,
        manifest,
        &dll[manifest_at..manifest_at + manifest_size],
    );
    // A chunk split in two, cut past the end of a block, which goes on in the next one.
    let system = sample("system.evtx");
    let split = chunk_of(&system, 3);
    let free = u32::from_le_bytes(split[48..52].try_into().unwrap()) as usize;
    let (head, tail) = (block(3) - 8192, block(3) + MIB);
    put(&mut image, head, &split[..5 * 4096]);
    put(&mut image, tail, &split[5 * 4096..free]);

    let carved = carve_everywhere(image, CarveOptions::new());
    let offsets = carved.chunk_offsets();
    for at in raw {
        assert!(
            offsets.contains(&(at as u64)),
            "raw chunk at {at}: {offsets:?}"
        );
    }
    let origins: Vec<_> = carved
        .chunk_origins()
        .filter_map(|origin| match origin {
            ChunkOrigin::Carved(chunk) => Some(chunk),
            _ => None,
        })
        .collect();
    for (at, log) in &compressed {
        let data = *at as u64..(at + log.len()) as u64;
        assert!(
            origins
                .iter()
                .any(|chunk| chunk.compression.is_some() && data.contains(&chunk.offset)),
            "compressed chunk in {data:?}: {origins:?}"
        );
    }
    let reassembled = origins
        .iter()
        .find(|chunk| chunk.offset == head as u64)
        .expect("the head of the split chunk");
    assert!(reassembled.is_reassembled(), "{reassembled:?}");
    assert!(
        carved
            .lone_records()
            .iter()
            .any(|record| record.offset == lone as u64),
        "{:?}",
        carved.lone_records()
    );
    assert!(
        carved
            .template_manifests()
            .iter()
            .any(|found| found.offset == manifest as u64),
        "{:?}",
        carved.template_manifests()
    );
}

/// Many chunks in NTFS-compressed data, more than the workers decode ahead at once, of logs
/// with other cluster sizes in turn: the cluster size the scan tries first changes from one
/// log to the next, while the workers have decoded the chunks after it with the one before.
#[test]
fn compressed_logs_of_changing_cluster_sizes_carve_the_same_on_any_thread_count() {
    let logs = [
        "ntfs_compressed/post-Security_c512.bin",
        "ntfs_compressed/post-Security_c1024.bin",
        "ntfs_compressed/post-Security_c2048.bin",
        "ntfs_compressed/post-Security_c4096.bin",
        "ntfs_compressed/issue_201_c4096.bin",
    ]
    .map(sample);
    let mut image = Vec::new();
    for n in 0..200 {
        let log = &logs[n % logs.len()];
        image.extend(noise(512 * (1 + n % 7), n as u64));
        image.extend_from_slice(log);
    }
    image.extend(noise(4096, 1));
    let carved = carve_everywhere(image, CarveOptions::new());
    assert!(!carved.chunk_offsets().is_empty());
}
