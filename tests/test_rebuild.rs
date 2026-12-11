//! Carved and damaged logs rebuilt as EVTX files, one for each log (`evtx::rebuild`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use evtx::carve::{CarveOptions, CarvedEvtx, ChunkOrigin, Scan};
use evtx::rebuild::{
    ExistingFiles, MemoryRebuild, OutputDir, Rebuild, RebuildOptions, RebuildReport, RecordSource,
};
use evtx::{EvtxParser, ParserSettings};

mod fixtures;
use fixtures::{
    BinXml, CLUSTER, EVTX_CHUNK_HEADER_SIZE, EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE,
    EVTX_RECORD_MAGIC, crafted_instance, crafted_record, noise, sample, samples_dir,
    synthetic_evtx, synthetic_evtx_records, value,
};

fn chunks_of(log: &[u8]) -> Vec<&[u8]> {
    log[EVTX_FILE_HEADER_SIZE..]
        .chunks_exact(EVTX_CHUNK_SIZE)
        .filter(|chunk| chunk.starts_with(b"ElfChnk\0"))
        .collect()
}

fn u16_at(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(data[at..at + 2].try_into().unwrap())
}
fn u32_at(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(data[at..at + 4].try_into().unwrap())
}
fn u64_at(data: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(data[at..at + 8].try_into().unwrap())
}

/// The hash of a name in a chunk's string table, of its UTF-16 code units.
fn name_hash(units: impl Iterator<Item = u16>) -> u16 {
    units.fold(0u32, |hash, unit| {
        hash.wrapping_mul(65599).wrapping_add(u32::from(unit))
    }) as u16
}

/// Checks an EVTX file byte by byte, without the parser: the file header, and each chunk's
/// header, CRC32s, records, string table and template table. Gives its records' IDs.
fn check_evtx_file(name: &str, file: &[u8]) -> Vec<u64> {
    assert!(file.len() > EVTX_FILE_HEADER_SIZE, "{name}");
    assert_eq!(
        (file.len() - EVTX_FILE_HEADER_SIZE) % EVTX_CHUNK_SIZE,
        0,
        "{name}"
    );
    let chunk_count = (file.len() - EVTX_FILE_HEADER_SIZE) / EVTX_CHUNK_SIZE;
    assert_eq!(&file[..8], b"ElfFile\0", "{name}");
    assert_eq!(u64_at(file, 8), 0, "{name}: first chunk");
    assert_eq!(
        u64_at(file, 16),
        chunk_count as u64 - 1,
        "{name}: last chunk"
    );
    assert_eq!(u32_at(file, 32), 128, "{name}: header size");
    assert_eq!(u16_at(file, 36), 1, "{name}: minor version");
    assert_eq!(u16_at(file, 38), 3, "{name}: major version");
    assert_eq!(u16_at(file, 40), 4096, "{name}: header block size");
    assert_eq!(
        u16_at(file, 42) as usize,
        chunk_count,
        "{name}: chunk count"
    );
    assert_eq!(u32_at(file, 120), 0, "{name}: flags");
    assert_eq!(
        u32_at(file, 124),
        crc32fast::hash(&file[..120]),
        "{name}: header CRC32"
    );
    assert!(file[128..EVTX_FILE_HEADER_SIZE].iter().all(|&b| b == 0));

    let mut ids = Vec::new();
    let mut number = 1u64;
    for (n, chunk) in file[EVTX_FILE_HEADER_SIZE..]
        .chunks_exact(EVTX_CHUNK_SIZE)
        .enumerate()
    {
        let at = format!("{name}: chunk {n}");
        assert_eq!(&chunk[..8], b"ElfChnk\0", "{at}");
        let (first_number, last_number) = (u64_at(chunk, 8), u64_at(chunk, 16));
        let (first_id, last_id) = (u64_at(chunk, 24), u64_at(chunk, 32));
        assert_eq!(u32_at(chunk, 40), 128, "{at}: header size");
        let last_record = u32_at(chunk, 44) as usize;
        let free = u32_at(chunk, 48) as usize;
        assert!(free <= EVTX_CHUNK_SIZE, "{at}");
        assert_eq!(
            u32_at(chunk, 52),
            crc32fast::hash(&chunk[EVTX_CHUNK_HEADER_SIZE..free]),
            "{at}: events CRC32"
        );
        assert!(chunk[56..124].iter().all(|&b| b == 0), "{at}: flags");
        let header_crc = crc32fast::hash(&[&chunk[..120], &chunk[128..512]].concat());
        assert_eq!(u32_at(chunk, 124), header_crc, "{at}: header CRC32");
        assert!(
            chunk[free..].iter().all(|&b| b == 0),
            "{at}: after the free space"
        );

        // The records, one after the other up to the free space.
        let mut offset = EVTX_CHUNK_HEADER_SIZE;
        let mut chunk_ids = Vec::new();
        let mut last_start = 0;
        while offset < free {
            assert_eq!(
                &chunk[offset..offset + 4],
                EVTX_RECORD_MAGIC,
                "{at}: {offset}"
            );
            let size = u32_at(chunk, offset + 4) as usize;
            assert_eq!(u32_at(chunk, offset + size - 4) as usize, size, "{at}");
            chunk_ids.push(u64_at(chunk, offset + 8));
            last_start = offset;
            offset += size;
        }
        assert_eq!(offset, free, "{at}");
        assert_eq!(last_start, last_record, "{at}: last record offset");
        assert_eq!(chunk_ids.first(), Some(&first_id), "{at}");
        assert_eq!(chunk_ids.last(), Some(&last_id), "{at}");
        assert_eq!(first_number, number, "{at}: first record number");
        assert_eq!(
            last_number,
            number + chunk_ids.len() as u64 - 1,
            "{at}: last record number"
        );
        number = last_number + 1;
        ids.extend(chunk_ids);

        // The string table: each name is in the bucket of its hash, with that hash.
        for bucket in 0..64 {
            let mut entry = u32_at(chunk, 128 + bucket * 4) as usize;
            let mut seen = 0;
            while entry != 0 {
                assert!((EVTX_CHUNK_HEADER_SIZE..free).contains(&entry), "{at}");
                let hash = u16_at(chunk, entry + 4);
                let len = u16_at(chunk, entry + 6) as usize;
                let units = (0..len).map(|i| u16_at(chunk, entry + 8 + 2 * i));
                assert_eq!(name_hash(units), hash, "{at}: name at {entry}");
                assert_eq!(hash as usize % 64, bucket, "{at}: name at {entry}");
                assert_eq!(u16_at(chunk, entry + 8 + 2 * len), 0, "{at}: NUL");
                entry = u32_at(chunk, entry) as usize;
                seen += 1;
                assert!(seen < 10_000, "{at}: a loop");
            }
        }
        // The template table: each definition is in the bucket of its GUID's hash.
        for bucket in 0..32 {
            let mut entry = u32_at(chunk, 384 + bucket * 4) as usize;
            let mut seen = 0;
            while entry != 0 {
                assert!((EVTX_CHUNK_HEADER_SIZE..free).contains(&entry), "{at}");
                let guid = &chunk[entry + 4..entry + 20];
                let units = guid
                    .chunks_exact(2)
                    .map(|u| u16::from_le_bytes([u[0], u[1]]));
                assert_eq!(name_hash(units) as usize % 32, bucket, "{at}: template");
                let size = u32_at(chunk, entry + 20) as usize;
                assert!(entry + 24 + size <= free, "{at}: template size");
                // It starts with a fragment header and ends with EOF.
                assert_eq!(chunk[entry + 24], 0x0f, "{at}: template at {entry}");
                assert_eq!(
                    chunk[entry + 24 + size - 1],
                    0x00,
                    "{at}: template at {entry}"
                );
                entry = u32_at(chunk, entry) as usize;
                seen += 1;
                assert!(seen < 10_000, "{at}: a loop");
            }
        }
    }
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{name}: IDs in order");
    assert_eq!(
        u64_at(file, 24),
        ids.last().unwrap() + 1,
        "{name}: next record ID"
    );
    ids
}

/// Each record of `parser` as JSON, which must all parse.
fn records_json<T: std::io::Read + std::io::Seek>(
    parser: EvtxParser<T>,
    settings: &ParserSettings,
) -> Vec<(u64, String)> {
    let mut parser = parser.with_configuration(settings.clone().num_threads(1));
    parser
        .records_json()
        .map(|record| {
            let record = record.unwrap();
            (record.event_record_id, record.data)
        })
        .collect()
}

/// The records that carving `image` prints, and the logs that rebuilding it writes, checked
/// (see `check_evtx_file`) and parsed with CRC32 checks on: their records, by file.
struct Rebuilt {
    printed: Vec<(u64, String)>,
    files: BTreeMap<String, Vec<(u64, String)>>,
    report: RebuildReport,
}

fn carve_and_rebuild(image: Vec<u8>, options: CarveOptions, recover: bool) -> Rebuilt {
    let mut carved = CarvedEvtx::with_options(Cursor::new(image), options).unwrap();
    let settings = ParserSettings::new().recover_records(recover);
    let printed = records_json(EvtxParser::from_read_seek(&mut carved).unwrap(), &settings);
    let rebuilt = Rebuild::from_carve(&mut carved)
        .options(RebuildOptions::new().recover_records(recover))
        .into_memory()
        .unwrap();
    Rebuilt {
        printed,
        files: parse_files(&rebuilt, encoding_rs::WINDOWS_1252),
        report: rebuilt.report,
    }
}

/// The files of a rebuild into memory, read with ANSI strings in `ansi`.
fn parse_files(
    rebuilt: &MemoryRebuild,
    ansi: evtx::AnsiCodec,
) -> BTreeMap<String, Vec<(u64, String)>> {
    assert_eq!(rebuilt.files.len(), rebuilt.report.files.len());
    let mut files = BTreeMap::new();
    for (file, listed) in rebuilt.files.iter().zip(&rebuilt.report.files) {
        assert_eq!(&file.file, listed);
        let (name, bytes, log) = (&file.file.file_name, &file.bytes, &file.file);
        let ids = check_evtx_file(name, bytes);
        let settings = ParserSettings::new()
            .ansi_codec(ansi)
            .validate_checksums(true);
        let parser = EvtxParser::from_buffer(bytes.clone()).unwrap();
        assert!(parser.header().validate_checksum(), "{name}");
        let records = records_json(parser, &settings);
        assert_eq!(
            records.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            ids,
            "{name}"
        );
        assert_eq!(log.records, ids.len() as u64, "{name}");
        assert_eq!(log.first.event_record_id, ids[0], "{name}");
        assert_eq!(log.last.event_record_id, *ids.last().unwrap(), "{name}");
        let missing: u64 = log.missing.iter().map(|gap| gap.count()).sum();
        assert_eq!(
            missing,
            ids.last().unwrap() - ids[0] + 1 - ids.len() as u64,
            "{name}"
        );
        assert!(files.insert(name.clone(), records).is_none());
    }
    files
}

fn rendered_set(records: &[(u64, String)]) -> BTreeSet<&str> {
    records.iter().map(|(_, json)| json.as_str()).collect()
}

/// A field of a record's JSON `System` element.
fn system(json: &str, field: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(json).unwrap();
    match &value["Event"]["System"][field] {
        serde_json::Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `log` with chunks `damaged` losing their first cluster (header and first records), so that
/// the rest of their records are lone records.
fn headless_chunks(log: &[u8], damaged: &[usize], seed: u64) -> Vec<u8> {
    let mut image = Vec::new();
    for (n, chunk) in chunks_of(log).into_iter().enumerate() {
        if damaged.contains(&n) {
            image.extend(noise(CLUSTER, seed + n as u64));
            image.extend_from_slice(&chunk[CLUSTER..]);
        } else {
            image.extend_from_slice(chunk);
        }
    }
    image
}

/// An image of several logs: whole chunks, chunks NTFS compressed, and lone records.
fn image_of_several_logs() -> Vec<u8> {
    let mut image = noise(3001, 1);
    for name in [
        "security.evtx",
        "Archive-ForwardedEvents-test.evtx",
        "E_Windows_system32_winevt_logs_Microsoft-Windows-CAPI2%4Operational.evtx",
        "E_Windows_system32_winevt_logs_Microsoft-Windows-Shell-Core%4Operational.evtx",
    ] {
        image.extend_from_slice(&sample(name)[EVTX_FILE_HEADER_SIZE..]);
        image.extend(noise(777, image.len() as u64));
    }
    image.resize(image.len().next_multiple_of(512), 0);
    image.extend(sample("ntfs_compressed/post-Security_c4096.bin"));
    image.extend(noise(5000, 2));
    image.extend(headless_chunks(&sample("system.evtx"), &[1, 4], 10));
    image.extend(noise(5000, 3));
    image
}

#[test]
fn a_carve_rebuilds_as_logs_with_the_records_it_prints() {
    for recover in [false, true] {
        let rebuilt = carve_and_rebuild(image_of_several_logs(), CarveOptions::new(), recover);
        let report = &rebuilt.report;
        assert_eq!(report.records_left_out(), 0, "{report:?}");
        assert!(!report.is_incomplete(), "{report:?}");

        // The same records, each rendered as carving printed it.
        let all: Vec<(u64, String)> = rebuilt.files.values().flatten().cloned().collect();
        assert_eq!(
            rendered_set(&all),
            rendered_set(&rebuilt.printed),
            "{recover}"
        );
        // None twice.
        let mut seen = BTreeMap::new();
        for (name, records) in &rebuilt.files {
            for (id, json) in records {
                if let Some(other) = seen.insert(json.clone(), name.clone()) {
                    panic!("{recover}: record {id} in {other} and {name}: {json}");
                }
            }
        }

        // Each file holds one log: one computer and one channel. The records whose template
        // was not found, and so have no `System` element, are in a file of their own.
        for (name, records) in &rebuilt.files {
            let file = report
                .files
                .iter()
                .find(|file| &file.file_name == name)
                .unwrap();
            let Some(named) = file.log.as_ref() else {
                assert!(name.starts_with("unknown-log"), "{name}");
                assert!(
                    records
                        .iter()
                        .all(|(_, json)| json.contains("UnknownTemplate"))
                );
                continue;
            };
            let logs: BTreeSet<(String, String)> = records
                .iter()
                .map(|(_, json)| (system(json, "Computer"), system(json, "Channel")))
                .collect();
            assert_eq!(logs.len(), 1, "{name}: {logs:?}");
            let (computer, channel) = logs.into_iter().next().unwrap();
            assert_eq!((&named.computer, &named.channel), (&computer, &channel));
        }
        let names: Vec<&str> = rebuilt.files.keys().map(String::as_str).collect();
        assert!(
            names.contains(&"Security_WIN-03DLIIOFRRA.evtx"),
            "{names:?}"
        );
        assert!(
            names.contains(&"Microsoft-Windows-CAPI2%4Operational_WIN-M5327EF98B9.evtx"),
            "{names:?}"
        );

        // Where they came from.
        let sources = |name: &str| {
            report
                .files
                .iter()
                .find(|file| file.file_name.starts_with(name))
                .unwrap_or_else(|| panic!("{name}: {names:?}"))
                .sources
        };
        let system_log = sources("System_WIN-P4SIAA0SQCO");
        assert!(
            system_log.get(RecordSource::LoneRecord) > 0,
            "{system_log:?}"
        );
        assert!(system_log.get(RecordSource::Chunk) > 0, "{system_log:?}");
        let total = |source| -> u64 {
            report
                .files
                .iter()
                .map(|file| file.sources.get(source))
                .sum()
        };
        assert!(
            total(RecordSource::CompressedChunk) > 0,
            "{:?}",
            report.files
        );
        if recover {
            assert!(total(RecordSource::Slack) > 0, "{:?}", report.files);
        }
    }
}

/// The records that the parser prints of `log`, and how many errors it prints.
fn printed(log: &[u8], settings: &ParserSettings) -> (Vec<(u64, String)>, u64) {
    let mut parser = EvtxParser::from_buffer(log.to_vec())
        .unwrap()
        .with_configuration(settings.clone().num_threads(1));
    let (mut records, mut errors) = (Vec::new(), 0);
    for record in parser.records_json() {
        match record {
            Ok(record) => records.push((record.event_record_id, record.data)),
            Err(_) => errors += 1,
        }
    }
    (records, errors)
}

#[test]
fn every_sample_log_rebuilds_record_by_record() {
    // Each record that the parser prints of a sample log, damaged ones too, is in the rebuilt
    // files once, and renders the same there; nothing else is. The parser's errors are the
    // records and chunks that the report says it could not read.
    let mut differences = Vec::new();
    let mut checked = 0;
    for entry in std::fs::read_dir(samples_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "evtx") {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let log = std::fs::read(&path).unwrap();
        for recover in [false, true] {
            let settings = ParserSettings::new().recover_records(recover);
            let (expected, errors) = printed(&log, &settings);
            let rebuilt = match Rebuild::from_evtx(Cursor::new(log.clone()))
                .options(RebuildOptions::new().recover_records(recover))
                .into_memory()
            {
                Ok(rebuilt) => rebuilt,
                Err(err) => {
                    // The parser can't read the file at all.
                    assert!(expected.is_empty(), "{name}: {err}");
                    continue;
                }
            };
            let report = &rebuilt.report;
            checked += expected.len();
            let input = report.inputs[0];
            assert_eq!(
                errors,
                input.unreadable_records + input.unreadable_chunks,
                "{name}, recover {recover}: {report:?}"
            );
            let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
            let got: Vec<(u64, String)> = files.into_values().flatten().collect();
            let got_set: BTreeSet<&(u64, String)> = got.iter().collect();
            assert_eq!(got_set.len(), got.len(), "{name}: a record written twice");
            let expected_set: BTreeSet<&(u64, String)> = expected.iter().collect();
            for record in got_set.difference(&expected_set) {
                differences.push(format!(
                    "{name} (recover {recover}): not printed: {record:?}"
                ));
            }
            // Every record that the parser prints can be written again.
            assert_eq!(
                report.records_left_out(),
                input.unreadable_records,
                "{name}: {report:?}"
            );
            for record in expected_set.difference(&got_set) {
                differences.push(format!(
                    "{name} (recover {recover}): not rebuilt: {record:?}"
                ));
            }
        }
    }
    assert!(checked > 50_000, "{checked}");
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

/// Security log record IDs by chunk.
fn chunk_ids(chunk: &[u8]) -> (u64, u64) {
    (u64_at(chunk, 24), u64_at(chunk, 32))
}

#[test]
fn the_report_names_the_records_of_the_chunks_lost() {
    let log = sample("security.evtx");
    let chunks = chunks_of(&log);
    let mut image = noise(1000, 5);
    let lost = [2, 5, 6];
    for (n, chunk) in chunks.iter().enumerate() {
        if !lost.contains(&n) {
            image.extend_from_slice(chunk);
        }
    }
    let rebuilt = carve_and_rebuild(image, CarveOptions::new().scan(Scan::ChunksOnly), false);
    // The log's computer was renamed after its first 42 records: those are a log of their own.
    let names: Vec<&str> = rebuilt.files.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "Security_37L4247F27-25.evtx",
            "Security_WIN-03DLIIOFRRA.evtx"
        ]
    );
    let log_report = &rebuilt.report.files[1];
    let expected = [
        (chunk_ids(chunks[2]).0, chunk_ids(chunks[2]).1),
        (chunk_ids(chunks[5]).0, chunk_ids(chunks[6]).1),
    ];
    let got: Vec<(u64, u64)> = log_report
        .missing
        .iter()
        .map(|gap| (*gap.ids().start(), *gap.ids().end()))
        .collect();
    assert_eq!(got, expected);
    // The records on either side of each gap give its timestamps.
    let records: BTreeMap<u64, &String> = rebuilt
        .files
        .values()
        .flatten()
        .map(|(id, json)| (*id, json))
        .collect();
    for gap in &log_report.missing {
        let (previous, next) = (gap.previous(), gap.next());
        assert!(records.contains_key(&previous.event_record_id));
        assert!(records.contains_key(&next.event_record_id));
        assert_eq!(previous.event_record_id, gap.ids().start() - 1);
        assert_eq!(next.event_record_id, gap.ids().end() + 1);
        assert!(previous.timestamp <= next.timestamp);
    }
    let json = serde_json::to_value(&rebuilt.report).unwrap();
    let file = &json["files"][1];
    assert_eq!(file["missing"][0]["first_id"], expected[0].0);
    assert_eq!(file["missing"][0]["last_id"], expected[0].1);
    assert_eq!(
        file["missing"][0]["count"],
        expected[0].1 - expected[0].0 + 1
    );
    assert_eq!(
        file["missing"][0]["previous"]["event_record_id"],
        expected[0].0 - 1
    );
    let missing: u64 = log_report.missing.iter().map(|gap| gap.count()).sum();
    assert_eq!(
        missing,
        expected.iter().map(|(a, b)| b - a + 1).sum::<u64>()
    );
}

#[test]
fn a_chunk_put_together_from_pieces_is_rebuilt_whole() {
    // Chunk 3 of the log is split in two, its second piece far after the rest of the log: the
    // carve puts it together, and its records go into the rebuilt log from the chunk.
    let log = sample("security.evtx");
    let chunks = chunks_of(&log);
    let split = chunks[3];
    let free = u32_at(split, 48) as usize;
    let at_break = 5 * CLUSTER;
    let mut image = noise(CLUSTER, 5);
    for (n, chunk) in chunks.iter().enumerate() {
        image.extend_from_slice(if n == 3 { &split[..at_break] } else { chunk });
    }
    image.extend(noise(3 * CLUSTER, 6));
    image.extend_from_slice(&split[at_break..free]);
    image.extend(noise(CLUSTER, 7));
    let carved = CarvedEvtx::new(Cursor::new(image.clone())).unwrap();
    let reassembled = (0..carved.chunk_count())
        .filter(|&n| match carved.chunk_origin(n) {
            Some(ChunkOrigin::Raw { extents, .. }) => extents.len() > 1,
            _ => false,
        })
        .count();
    assert_eq!(reassembled, 1);
    let rebuilt = carve_and_rebuild(image, CarveOptions::new(), false);
    let (first, last) = chunk_ids(split);
    let ids: BTreeSet<u64> = rebuilt
        .files
        .values()
        .flatten()
        .map(|(id, _)| *id)
        .collect();
    assert!((first..=last).all(|id| ids.contains(&id)));
    for file in &rebuilt.report.files {
        assert!(file.missing.is_empty(), "{}", file.file_name);
        assert_eq!(
            file.sources.get(RecordSource::LoneRecord),
            0,
            "{}",
            file.file_name
        );
    }
    assert_eq!(
        rendered_set(&rebuilt.printed),
        rendered_set(
            &rebuilt
                .files
                .values()
                .flatten()
                .cloned()
                .collect::<Vec<_>>()
        )
    );
}

/// `chunk` with each record's timestamp moved by `delta` (in FILETIME units) and its CRC32s
/// computed again: another generation of the same log, with the same record IDs.
fn later_generation(chunk: &[u8], delta: u64) -> Vec<u8> {
    let mut chunk = chunk.to_vec();
    let free = u32_at(&chunk, 48) as usize;
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    while at < free && chunk[at..].starts_with(EVTX_RECORD_MAGIC) {
        let size = u32_at(&chunk, at + 4) as usize;
        let time = u64_at(&chunk, at + 16) + delta;
        chunk[at + 16..at + 24].copy_from_slice(&time.to_le_bytes());
        at += size;
    }
    let events = crc32fast::hash(&chunk[EVTX_CHUNK_HEADER_SIZE..free]);
    chunk[52..56].copy_from_slice(&events.to_le_bytes());
    let header = crc32fast::hash(&[&chunk[..120], &chunk[128..512]].concat());
    chunk[124..128].copy_from_slice(&header.to_le_bytes());
    chunk
}

/// `chunk` as it was when it held only its records that end within `len` bytes: the rest of it
/// zeros, and its header and CRC32s to match.
fn older_copy(chunk: &[u8], len: usize) -> Vec<u8> {
    let mut chunk = chunk.to_vec();
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    let mut last = at;
    while chunk[at..].starts_with(EVTX_RECORD_MAGIC) && at + u32_at(&chunk, at + 4) as usize <= len
    {
        last = at;
        at += u32_at(&chunk, at + 4) as usize;
    }
    let last_id = u64_at(&chunk, last + 8);
    let first_id = u64_at(&chunk, 24);
    let first_number = u64_at(&chunk, 8);
    chunk[at..].fill(0);
    chunk[16..24].copy_from_slice(&(first_number + last_id - first_id).to_le_bytes());
    chunk[32..40].copy_from_slice(&last_id.to_le_bytes());
    chunk[44..48].copy_from_slice(&(last as u32).to_le_bytes());
    chunk[48..52].copy_from_slice(&(at as u32).to_le_bytes());
    let events = crc32fast::hash(&chunk[EVTX_CHUNK_HEADER_SIZE..at]);
    chunk[52..56].copy_from_slice(&events.to_le_bytes());
    let header = crc32fast::hash(&[&chunk[..120], &chunk[128..512]].concat());
    chunk[124..128].copy_from_slice(&header.to_le_bytes());
    chunk
}

#[test]
fn generations_of_a_log_come_out_as_files_of_their_own() {
    const DAY: u64 = 24 * 3600 * 10_000_000;
    let log = sample("security.evtx");
    let chunks = chunks_of(&log);
    let mut image = noise(1000, 7);
    // An older copy of chunk 3, from when it held fewer records: its records are copies. (A
    // copy cut short in its records is a copy of the chunk to the carve, which drops it.)
    image.extend(older_copy(chunks[3], 20_000));
    // A later generation of the log's first two chunks (cleared, then written again), before
    // the log itself.
    image.extend(later_generation(chunks[0], 30 * DAY));
    image.extend(later_generation(chunks[1], 30 * DAY));
    for chunk in &chunks {
        image.extend_from_slice(chunk);
    }
    image.extend(noise(70_000, 8));
    let rebuilt = carve_and_rebuild(image, CarveOptions::new(), false);
    let report = &rebuilt.report;
    assert_eq!(report.records_left_out(), 0);
    assert!(report.duplicates > 0, "{report:?}");

    // The log has two computers (it was renamed after record 42), each in two generations.
    let names: Vec<&str> = rebuilt.files.keys().map(String::as_str).collect();
    assert_eq!(
        names,
        [
            "Security_37L4247F27-25.evtx",
            "Security_37L4247F27-25_gen2.evtx",
            "Security_WIN-03DLIIOFRRA.evtx",
            "Security_WIN-03DLIIOFRRA_gen2.evtx",
        ]
    );
    let generation = |n: u32| -> Vec<(u64, String)> {
        let mut records: Vec<(u64, String)> = rebuilt
            .files
            .iter()
            .filter(|(name, _)| {
                let file = report.files.iter().find(|f| &&f.file_name == name).unwrap();
                file.generation.get() == n
            })
            .flat_map(|(_, records)| records.clone())
            .collect();
        records.sort();
        records
    };
    // The log as it was, whole; and the later generation's records.
    let mut original: Vec<(u64, String)> = records_json(
        EvtxParser::from_buffer(log.clone()).unwrap(),
        &ParserSettings::new(),
    );
    original.sort();
    assert_eq!(generation(1), original);
    let (first, _) = chunk_ids(chunks[0]);
    let (_, last) = chunk_ids(chunks[1]);
    assert_eq!(
        generation(2).iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        (first..=last).collect::<Vec<_>>()
    );
    // Nothing lost: every record printed is in one of them.
    let all: Vec<(u64, String)> = rebuilt.files.values().flatten().cloned().collect();
    assert_eq!(rendered_set(&all), rendered_set(&rebuilt.printed));
    let file = |name: &str| report.files.iter().find(|f| f.file_name == name).unwrap();
    let first = file("Security_WIN-03DLIIOFRRA.evtx");
    let second = file("Security_WIN-03DLIIOFRRA_gen2.evtx");
    assert_eq!((first.generation.get(), first.generations.get()), (1, 2));
    assert_eq!((second.generation.get(), second.generations.get()), (2, 2));
    assert!(first.missing.is_empty());
}

/// A one-chunk log of `records`, each naming its computer and channel through a template.
fn log_naming(records: &[(&str, &str)]) -> Vec<u8> {
    synthetic_evtx_records(records.len(), |i, binxml: &mut BinXml| {
        let (computer, channel) = records[i];
        let values = vec![
            value(0x01, move |b: &mut BinXml| {
                b.utf16(computer);
            }),
            value(0x01, move |b: &mut BinXml| {
                b.utf16(channel);
            }),
        ];
        binxml.fragment_header();
        if i == 0 {
            binxml.template_instance(
                |body| {
                    body.open("Event", true)
                        .close_start()
                        .open("System", true)
                        .close_start()
                        .open("Computer", true)
                        .close_start()
                        .substitution(0, 0x01)
                        .end_element()
                        .open("Channel", true)
                        .close_start()
                        .substitution(1, 0x01)
                        .end_element()
                        .end_element()
                        .end_element();
                },
                values,
            );
        } else {
            binxml.template_ref(values);
        }
        binxml.eof();
    })
}

#[test]
fn hostile_log_names_give_safe_file_names() {
    let long = "A".repeat(600);
    let records = [
        ("..\\..\\x", "Security"),
        ("pc", "../../../etc/passwd"),
        ("CON", "NUL"),
        ("pc", "a\0b"),
        ("pc", ".."),
        ("pc", ""),
        (long.as_str(), long.as_str()),
        ("C:", "\\\\server\\share"),
        ("pc", "Security."),
        ("PC", "Security."),
    ];
    let log = log_naming(&records);
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    let report = Rebuild::from_evtx(Cursor::new(log.clone()))
        .write_to(&OutputDir::new(&out))
        .unwrap();
    assert_eq!(report.files.len(), records.len(), "{report:?}");
    // Everything is in the directory, one file for each log.
    let written: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    assert_eq!(written.len(), records.len());
    let mut names = BTreeSet::new();
    for entry in &written {
        assert!(entry.file_type().unwrap().is_file());
        let name = entry.file_name().into_string().unwrap();
        assert!(name.ends_with(".evtx") && name.len() <= 255, "{name}");
        assert!(!name.contains(['/', '\\', ':', '\0']), "{name}");
        assert!(!name.starts_with('.'), "{name}");
        assert!(names.insert(name.to_lowercase()), "{name} twice");
        let bytes = std::fs::read(entry.path()).unwrap();
        check_evtx_file(&name, &bytes);
    }
    // Nothing outside it.
    let around: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(around.len(), 1);
    // The report names each log as the record does.
    assert!(
        report
            .files
            .iter()
            .any(|f| f.log.as_ref().unwrap().computer == "..\\..\\x")
    );

    // A second run refuses to write over the files, unless told to.
    let failure = Rebuild::from_evtx(Cursor::new(log.clone()))
        .write_to(&OutputDir::new(&out))
        .unwrap_err();
    assert!(failure.completed.is_empty(), "{failure:?}");
    Rebuild::from_evtx(Cursor::new(log))
        .write_to(&OutputDir::new(&out).existing_files(ExistingFiles::Replace))
        .unwrap();
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), records.len());
}

#[test]
fn a_log_name_in_every_record_does_not_open_a_file_for_each() {
    // 6,000 records, each naming another computer: past 4,096 logs, the rest go to the log of
    // records whose log is not known.
    let names: Vec<String> = (0..6000).map(|i| format!("host-{i}")).collect();
    let mut image = Vec::new();
    for part in names.chunks(300) {
        let records: Vec<(&str, &str)> = part.iter().map(|n| (n.as_str(), "Security")).collect();
        image.extend_from_slice(&log_naming(&records)[EVTX_FILE_HEADER_SIZE..]);
    }
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let rebuilt = Rebuild::from_carve(&mut carved).into_memory().unwrap();
    let report = &rebuilt.report;
    assert_eq!(report.records_left_out(), 0, "{report:?}");
    let named = report.files.iter().filter(|f| f.log.is_some()).count();
    assert_eq!(named, 4096);
    let unknown: u64 = report
        .files
        .iter()
        .filter(|f| f.log.is_none())
        .map(|f| f.records)
        .sum();
    assert_eq!(unknown, 6000 - 4096);
    // Those records named a log: the report says why they are in the unknown log's file.
    assert_eq!(report.past_log_limit, 6000 - 4096);
    assert_eq!(rebuilt.files.len(), report.files.len());
}

#[test]
fn many_copies_of_one_record_id_are_bounded() {
    // 3,000 records with ID 1 to 10, each different: at most 128 generations of the log, and
    // the rest counted as left out.
    let mut image = Vec::new();
    for part in 0..300 {
        let records: Vec<(&str, &str)> = (0..10).map(|_| ("pc", "Security")).collect();
        let mut log = log_naming(&records);
        // Each chunk's records differ in their timestamps.
        let chunk = later_generation(&log[EVTX_FILE_HEADER_SIZE..], part * 1000);
        log.truncate(EVTX_FILE_HEADER_SIZE);
        log.extend(chunk);
        image.extend_from_slice(&log[EVTX_FILE_HEADER_SIZE..]);
    }
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let report = Rebuild::from_carve(&mut carved)
        .into_memory()
        .unwrap()
        .report;
    assert_eq!(report.files.len(), 128);
    let written: u64 = report.files.iter().map(|f| f.records).sum();
    assert_eq!(written + report.over_file_limit, 3000);
    assert_eq!(report.over_file_limit, 3000 - 1280);
    assert_eq!(report.records_left_out(), report.over_file_limit);
}

/// A one-record log whose `System` element `system` writes in the template, with `values`.
fn log_with_system(system: impl FnOnce(&mut BinXml), values: Vec<fixtures::Value<'_>>) -> Vec<u8> {
    let mut system = Some(system);
    let mut values = Some(values);
    synthetic_evtx(|binxml| {
        binxml.fragment_header();
        binxml.template_instance(
            |body| {
                body.open("Event", true)
                    .close_start()
                    .open("System", true)
                    .close_start();
                system.take().unwrap()(body);
                body.end_element().end_element();
            },
            values.take().unwrap(),
        );
        binxml.eof();
    })
}

/// The one log that rebuilding `log` writes.
fn rebuild_one(log: Vec<u8>, ansi: evtx::AnsiCodec) -> (RebuildReport, Vec<(u64, String)>) {
    let (printed, errors) = printed(&log, &ParserSettings::new().ansi_codec(ansi));
    if errors > 0 {
        let mut parser = EvtxParser::from_buffer(log.clone()).unwrap();
        let errors: Vec<String> = parser
            .records_json()
            .filter_map(|r| r.err())
            .map(|err| fixtures::causes(&err))
            .collect();
        panic!("{errors:?}");
    }
    let rebuilt = Rebuild::from_evtx(Cursor::new(log))
        .options(RebuildOptions::new().ansi_codec(ansi))
        .into_memory()
        .unwrap();
    let files = parse_files(&rebuilt, ansi);
    let got: Vec<_> = files.into_values().flatten().collect();
    if rebuilt.report.records_left_out() == 0 {
        assert_eq!(got, printed);
    }
    (rebuilt.report, got)
}

#[test]
fn a_computer_that_holds_an_element_names_no_log() {
    // `<Computer><x>Security</x></Computer>`: not a name, whether the template or a value
    // holds the element.
    let literal = log_with_system(
        |body| {
            body.open("Computer", true)
                .close_start()
                .open("x", true)
                .close_start()
                .text("Security")
                .end_element()
                .end_element()
                .open("Channel", true)
                .close_start()
                .text("Security")
                .end_element();
        },
        vec![],
    );
    let in_value = log_with_system(
        |body| {
            body.open("Computer", true)
                .close_start()
                .substitution(0, 0x21)
                .end_element()
                .open("Channel", true)
                .close_start()
                .text("Security")
                .end_element();
        },
        vec![value(0x21, |b: &mut BinXml| {
            b.fragment_header()
                .open("x", false)
                .close_start()
                .text("Security")
                .end_element()
                .eof();
        })],
    );
    for log in [literal, in_value] {
        let (report, records) = rebuild_one(log, encoding_rs::WINDOWS_1252);
        assert_eq!(records.len(), 1);
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].log, None);
        assert_eq!(report.files[0].file_name, "unknown-log.evtx");
        assert_eq!(report.past_log_limit, 0);
    }
}

#[test]
fn an_ansi_computer_name_is_read_with_the_ansi_codec() {
    let log = log_with_system(
        |body| {
            body.open("Computer", true)
                .close_start()
                .substitution(0, 0x02)
                .end_element()
                .open("Channel", true)
                .close_start()
                .text("Security")
                .end_element();
        },
        vec![value(0x02, |b: &mut BinXml| {
            b.raw(b"PC-\xc0");
        })],
    );
    let (report, _) = rebuild_one(log, encoding_rs::WINDOWS_1251);
    let name = report.files[0].log.as_ref().unwrap();
    assert_eq!(name.computer, "PC-\u{410}");
    assert_eq!(report.files[0].file_name, "Security_PC-\u{410}.evtx");
}

#[test]
fn a_record_that_would_render_otherwise_is_left_out() {
    // A BinXML value that the rebuild can't read token by token: its bytes name things by
    // their place in this chunk, so it is not written as it is into another.
    let log = log_with_system(
        |body| {
            body.open("Computer", true)
                .close_start()
                .text("pc")
                .end_element()
                .open("Channel", true)
                .close_start()
                .text("Security")
                .end_element()
                .open("Data", true)
                .close_start()
                .substitution(0, 0x21)
                .end_element();
        },
        vec![value(0x21, |b: &mut BinXml| {
            b.fragment_header()
                .open("x", false)
                .close_start()
                .raw(&[0x05, 0x21, 0x00, 0x00])
                .end_element()
                .eof();
        })],
    );
    let (report, records) = rebuild_one(log, encoding_rs::WINDOWS_1252);
    assert_eq!(report.not_rewritten, 1, "{report:?}");
    assert!(records.is_empty());
}

/// Records that `evtx_dump` prints of `log` as XML, by ID: those of the chunk renderer.
fn printed_by_chunks(log: &[u8], settings: &ParserSettings) -> Vec<u64> {
    let mut parser = EvtxParser::from_buffer(log.to_vec())
        .unwrap()
        .with_configuration(settings.clone().num_threads(1));
    let mut ids = Vec::new();
    for chunk in parser.chunks_xml_bytes(true) {
        let text = String::from_utf8(chunk.data).unwrap();
        for line in text.lines() {
            if let Some(banner) = line.strip_prefix("Record ") {
                ids.push(banner.split(' ').next().unwrap().parse().unwrap());
            }
        }
    }
    ids
}

/// A record naming its log, with an `<x>` element whose attribute holds an element when
/// `bad`: then it is read, and fails to render.
fn record_that_may_not_render(binxml: &mut BinXml, bad: bool) {
    let value_type = if bad { 0x21 } else { 0x01 };
    binxml.fragment_header();
    binxml.template_instance(
        |body| {
            body.open("Event", true)
                .close_start()
                .open("System", true)
                .close_start()
                .open("Computer", true)
                .close_start()
                .text("pc")
                .end_element()
                .open("Channel", true)
                .close_start()
                .text("Security")
                .end_element()
                .end_element();
            body.open_with_attributes("x", true)
                .attribute("k")
                .substitution(0, value_type)
                .close_start()
                .end_element();
            body.end_element();
        },
        vec![value(value_type, move |value: &mut BinXml| {
            if bad {
                value
                    .fragment_header()
                    .open("in", false)
                    .close_empty()
                    .eof();
            } else {
                value.utf16("v");
            }
        })],
    );
    binxml.eof();
}

#[test]
fn records_inside_slack_noise_are_rebuilt_as_they_are_printed() {
    // Record 1 is live. In the chunk's slack, record 2 claims the bytes of record 3 too, and
    // fails to render: the parser carves record 3 from inside it, and so must the rebuild.
    let mut log = synthetic_evtx_records(3, |i, binxml| record_that_may_not_render(binxml, i == 1));
    let chunk = &mut log[EVTX_FILE_HEADER_SIZE..];
    let size_at = |chunk: &[u8], at: usize| u32_at(chunk, at + 4) as usize;
    let first = EVTX_CHUNK_HEADER_SIZE;
    let noise = first + size_at(chunk, first);
    let inside = noise + size_at(chunk, noise);
    let end = inside + size_at(chunk, inside);
    let claimed = (end + 4 - noise) as u32;
    chunk[noise + 4..noise + 8].copy_from_slice(&claimed.to_le_bytes());
    chunk[end..end + 4].copy_from_slice(&claimed.to_le_bytes());
    // Only record 1 is live.
    for (at, value) in [(16, 1u64), (32, 1)] {
        chunk[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    chunk[44..48].copy_from_slice(&(first as u32).to_le_bytes());
    chunk[48..52].copy_from_slice(&(noise as u32).to_le_bytes());
    let events = evtx::checksum_ieee(&chunk[first..noise]);
    chunk[52..56].copy_from_slice(&events.to_le_bytes());
    let header = evtx::checksum_ieee(&[&chunk[..120], &chunk[128..first]].concat());
    chunk[124..128].copy_from_slice(&header.to_le_bytes());

    let settings = ParserSettings::new().recover_records(true);
    assert_eq!(printed_by_chunks(&log, &settings), [1, 3]);
    let rebuilt = Rebuild::from_evtx(Cursor::new(log))
        .options(RebuildOptions::new().recover_records(true))
        .into_memory()
        .unwrap();
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    let ids: Vec<u64> = files.values().flatten().map(|(id, _)| *id).collect();
    assert_eq!(ids, [1, 3], "{:?}", rebuilt.report);
    assert_eq!(rebuilt.report.records_left_out(), 0);
}

#[test]
fn finding_log_names_does_not_take_from_what_a_chunk_may_render() {
    // 300 records of one template of 2,000 elements, more than one chunk may render: the
    // parser prints the first 197. Their `Computer` is a literal and a value, which only a
    // record's tree shows: finding it must not leave records unrendered that the parser prints.
    let records = 300;
    let log = synthetic_evtx_records(records, |i, binxml| {
        let values = vec![value(0x01, |b: &mut BinXml| {
            b.utf16("c");
        })];
        binxml.fragment_header();
        if i == 0 {
            binxml.template_instance(
                |body| {
                    body.open("Event", true)
                        .close_start()
                        .open("System", true)
                        .close_start()
                        .open("Computer", true)
                        .close_start()
                        .text("p")
                        .substitution(0, 0x01)
                        .end_element()
                        .open("Channel", true)
                        .close_start()
                        .text("Security")
                        .end_element()
                        .end_element();
                    body.open("e", true).close_empty();
                    for _ in 1..2000 {
                        body.reopen(true).close_empty();
                    }
                    body.end_element();
                },
                values,
            );
        } else {
            binxml.template_ref(values);
        }
        binxml.eof();
    });
    let printed = printed_by_chunks(&log, &ParserSettings::new());
    let rebuilt = Rebuild::from_evtx(Cursor::new(log)).into_memory().unwrap();
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    assert_eq!(files.keys().collect::<Vec<_>>(), ["Security_pc.evtx"]);
    let ids: Vec<u64> = files["Security_pc.evtx"]
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert!(printed.len() > 150);
    assert_eq!(ids, printed);
}

/// `chunk` with its records numbered from `first_id`, and its CRC32s computed again.
fn renumbered(chunk: &[u8], first_id: u64) -> Vec<u8> {
    let mut chunk = chunk.to_vec();
    let free = u32_at(&chunk, 48) as usize;
    let mut at = EVTX_CHUNK_HEADER_SIZE;
    let mut id = first_id;
    while at < free && chunk[at..].starts_with(EVTX_RECORD_MAGIC) {
        chunk[at + 8..at + 16].copy_from_slice(&id.to_le_bytes());
        at += u32_at(&chunk, at + 4) as usize;
        id += 1;
    }
    chunk[24..32].copy_from_slice(&first_id.to_le_bytes());
    chunk[32..40].copy_from_slice(&(id - 1).to_le_bytes());
    let events = crc32fast::hash(&chunk[EVTX_CHUNK_HEADER_SIZE..free]);
    chunk[52..56].copy_from_slice(&events.to_le_bytes());
    let header = crc32fast::hash(&[&chunk[..120], &chunk[128..512]].concat());
    chunk[124..128].copy_from_slice(&header.to_le_bytes());
    chunk
}

/// A one-record chunk of the log `pc`/`Security`, with ID `id`, whose template has `elements`
/// more elements called `name`. With `bad`, it holds a BinXML value that the parser renders
/// and the rebuild can't read (see `a_record_that_would_render_otherwise_is_left_out`).
fn chunk_of_one_record(id: u64, name: &str, elements: usize, bad: bool) -> Vec<u8> {
    let log = synthetic_evtx(|binxml| {
        binxml.fragment_header();
        binxml.template_instance(
            |body| {
                body.open("Event", true)
                    .close_start()
                    .open("System", true)
                    .close_start()
                    .open("Computer", true)
                    .close_start()
                    .text("pc")
                    .end_element()
                    .open("Channel", true)
                    .close_start()
                    .text("Security")
                    .end_element()
                    .end_element()
                    .open("Data", true)
                    .close_start()
                    .substitution(0, 0x21)
                    .end_element();
                body.open(name, true).close_empty();
                for _ in 1..elements {
                    body.reopen(true).close_empty();
                }
                body.end_element();
            },
            vec![value(0x21, move |b: &mut BinXml| {
                b.fragment_header().open("x", false).close_start();
                if bad {
                    b.raw(&[0x05, 0x21, 0x00, 0x00]);
                }
                b.end_element().eof();
            })],
        );
        binxml.eof();
    });
    renumbered(&log[EVTX_FILE_HEADER_SIZE..], id)
}

#[test]
fn templates_read_for_records_that_could_not_be_written_are_not_kept() {
    // 60 records whose templates of 5,000 elements each are read, more than 16 MiB in all,
    // but whose BinXML can't be written; then one that can. What was read for the first ones
    // is let go once it takes too much: the last record is still written.
    let mut image = Vec::new();
    for id in 1..=60 {
        image.extend(chunk_of_one_record(id, &format!("e{id}"), 5000, true));
    }
    image.extend(chunk_of_one_record(61, "e", 10, false));
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let rebuilt = Rebuild::from_carve(&mut carved).into_memory().unwrap();
    let report = &rebuilt.report;
    assert_eq!(report.inputs[0].unreadable_records, 0, "{report:?}");
    assert_eq!(report.not_rewritten, 60, "{report:?}");
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    let ids: Vec<u64> = files.values().flatten().map(|(id, _)| *id).collect();
    assert_eq!(ids, [61], "{report:?}");
}

/// Reads `inner`, and fails once more than `limit` bytes were read.
struct FailsAfter<R> {
    inner: R,
    read: usize,
    limit: usize,
}

impl<R: std::io::Read> std::io::Read for FailsAfter<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.read > self.limit {
            return Err(std::io::Error::other("the disk is gone"));
        }
        let n = self.inner.read(buf)?;
        self.read += n;
        Ok(n)
    }
}

impl<R: std::io::Seek> std::io::Seek for FailsAfter<R> {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
fn a_rebuild_that_stops_leaves_no_file_that_looks_like_a_log() {
    // The source can be read once, and 8 chunks more: the rebuild stops while it writes the
    // log of `WIN-03DLIIOFRRA`.
    let log = sample("security.evtx");
    let source = FailsAfter {
        limit: log.len() + 8 * EVTX_CHUNK_SIZE,
        inner: Cursor::new(log),
        read: 0,
    };
    let dir = tempfile::tempdir().unwrap();
    let failure = Rebuild::from_evtx(source)
        .write_to(&OutputDir::new(dir.path()))
        .unwrap_err();
    assert!(
        matches!(failure.cause, evtx::rebuild::RebuildError::Read { .. }),
        "{failure:?}"
    );
    // The failure names the files that it completed.
    let completed: Vec<&str> = failure
        .completed
        .iter()
        .map(|file| file.file_name.as_str())
        .collect();
    assert_eq!(completed, ["Security_37L4247F27-25.evtx"]);
    // The logs written before are whole; the one being written is not there.
    let mut left: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["Security_37L4247F27-25.evtx"]);
    let file = std::fs::read(dir.path().join(&left[0])).unwrap();
    check_evtx_file(&left[0], &file);
}

#[test]
fn a_generation_with_no_record_that_can_be_written_has_no_file_nor_number() {
    // Records 1 and 2 of a log, twice: a day apart, and the older ones can't be written. The
    // log has one generation with a file, named and counted as the only one.
    const DAY: u64 = 24 * 3600 * 10_000_000;
    let mut image = Vec::new();
    for id in 1..=2 {
        image.extend(chunk_of_one_record(id, "e", 1, true));
    }
    for id in 1..=2 {
        image.extend(later_generation(
            &chunk_of_one_record(id, "e", 1, false),
            DAY,
        ));
    }
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let rebuilt = Rebuild::from_carve(&mut carved).into_memory().unwrap();
    let report = &rebuilt.report;
    assert_eq!(report.generations_not_written, 1, "{report:?}");
    assert_eq!(report.not_rewritten, 2);
    assert_eq!(report.files.len(), 1);
    let file = &report.files[0];
    assert_eq!(file.file_name, "Security_pc.evtx");
    assert_eq!((file.generation.get(), file.generations.get()), (1, 1));
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    let ids: Vec<u64> = files.values().flatten().map(|(id, _)| *id).collect();
    assert_eq!(ids, [1, 2]);
}

#[test]
fn the_report_counts_the_lone_records_that_the_carve_left_out() {
    // A lone record with so many values that its synthetic template does not fit in a chunk:
    // the carve leaves it out, and the rebuild's report says so (it said nothing before).
    let many: Vec<(u8, Vec<u8>)> = (0..12_000).map(|_| (0x00, Vec::new())).collect();
    let mut image = noise(1000, 3);
    image.extend(crafted_record(8, &crafted_instance(0x66, 600, &[], &many)));
    image.extend(noise(1000, 4));
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    assert_eq!(carved.lone_records().len(), 1);
    assert_eq!(carved.lone_records()[0].planned_chunk, None);
    let report = Rebuild::from_carve(&mut carved)
        .into_memory()
        .unwrap()
        .report;
    let carve = report.inputs[0].carve.unwrap();
    assert_eq!(carve.lone_records.too_large, 1, "{report:?}");
    assert_eq!(report.records_left_out(), 1, "{report:?}");
    assert!(report.is_incomplete());
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["records_left_out"], 1, "{json}");
    assert_eq!(json["incomplete"], true, "{json}");
    assert_eq!(
        json["inputs"][0]["carve"]["lone_records"]["too_large"], 1,
        "{json}"
    );
}

#[test]
fn a_carve_s_rebuild_says_which_records_came_from_compressed_chunks() {
    // Every rebuild of a carve counts the chunks that it decoded from LZNT1 data as such.
    let image =
        std::fs::read(samples_dir().join("ntfs_compressed/post-Security_c512.bin")).unwrap();
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let report = Rebuild::from_carve(&mut carved)
        .into_memory()
        .unwrap()
        .report;
    assert!(!report.files.is_empty());
    for file in &report.files {
        assert_eq!(file.sources.get(RecordSource::Chunk), 0, "{file:?}");
        assert_eq!(
            file.sources.get(RecordSource::CompressedChunk),
            file.records,
            "{file:?}"
        );
    }
    assert!(report.inputs[0].carve.is_some());
}

#[test]
fn records_found_in_several_inputs_come_out_once() {
    // A log, and a carve of an image that holds the same log: each record comes out once, and
    // each file says how many of its records each input gave.
    let log = sample("post-Security.evtx");
    let mut image = noise(1000, 1);
    image.extend_from_slice(&log[4096..]);
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let alone = Rebuild::from_evtx(Cursor::new(log.clone()))
        .into_memory()
        .unwrap();
    let both = Rebuild::new()
        .evtx(Cursor::new(log))
        .carve(&mut carved)
        .into_memory()
        .unwrap();
    let report = &both.report;
    assert_eq!(report.inputs.len(), 2);
    assert_eq!(report.inputs[0].records, report.inputs[1].records);
    assert!(report.inputs[0].carve.is_none());
    assert!(report.inputs[1].carve.is_some());
    assert_eq!(report.duplicates, report.inputs[1].records, "{report:?}");
    assert_eq!(
        parse_files(&both, encoding_rs::WINDOWS_1252),
        parse_files(&alone, encoding_rs::WINDOWS_1252)
    );
    for file in &report.files {
        // The first input gave every record, and the second none that it did not have.
        let counts: Vec<(usize, u64)> = file
            .inputs
            .iter()
            .map(|input| (input.input, input.records))
            .collect();
        assert_eq!(counts, [(0, file.records)], "{}", file.file_name);
    }
}
