//! Carved and damaged logs rebuilt as EVTX files, one for each log (`evtx::rebuild`).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use evtx::carve::{CarveOptions, CarvedEvtx, ChunkOrigin, Scan};
use evtx::rebuild::{
    CarveInput, EvtxInput, InputKind, MemoryRebuild, OnExisting, OutputDir, Rebuild,
    RebuildErrorKind, RebuildReport, RebuiltFile, RebuiltLog,
};
use evtx::{EvtxParser, ParserSettings, Timestamp};

use crate::fixtures::{
    self, BinXml, CLUSTER, Counted, EVTX_CHUNK_HEADER_SIZE, EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE,
    EVTX_RECORD_MAGIC, FailsAfter, RenderedChunks, crafted_instance, crafted_record, json_by_id,
    noise, records_in, sample, samples_dir, synthetic_evtx, synthetic_evtx_records, value,
    with_header_time,
};

/// A rebuild of the EVTX file `log`, held in memory.
fn rebuild_evtx(log: Vec<u8>) -> Rebuild<'static> {
    Rebuild::new().evtx(EvtxInput::from_reader("log", Cursor::new(log)))
}

/// A rebuild of `carved`.
fn rebuild_carve<R: std::io::Read + std::io::Seek>(carved: &mut CarvedEvtx<R>) -> Rebuild<'_> {
    Rebuild::new().carve(CarveInput::new("carve", carved))
}

/// The file of `report` called `name`, and its log.
fn file_named<'r>(report: &'r RebuildReport, name: &str) -> (&'r RebuiltLog, &'r RebuiltFile) {
    report
        .logs
        .iter()
        .flat_map(|log| log.files.iter().map(move |file| (log, file)))
        .find(|(_, file)| file.file_name == name)
        .unwrap_or_else(|| panic!("no file {name}: {report:?}"))
}

/// Checks that each input's counts balance: each record it held is written, dropped as a
/// copy, or lost.
fn check_balance(report: &RebuildReport) {
    for input in &report.inputs {
        assert_eq!(
            input.records,
            input.written + input.duplicates + input.losses.total(),
            "{input:?}"
        );
    }
    let written: u64 = report.files().map(|file| file.records).sum();
    let from_inputs: u64 = report.inputs.iter().map(|input| input.written).sum();
    assert_eq!(written, from_inputs, "{report:?}");
}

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
    let rebuilt = rebuild_carve(&mut carved)
        .recover_records(recover)
        .write_to_memory()
        .unwrap();
    check_balance(&rebuilt.report);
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
    assert_eq!(rebuilt.files.len(), rebuilt.report.files().count());
    let mut files = BTreeMap::new();
    for file in &rebuilt.files {
        let (_, log) = file_named(&rebuilt.report, &file.file_name);
        let (name, bytes) = (&file.file_name, &file.bytes);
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
        let missing: u64 = log.missing.iter().map(|gap| gap.count).sum();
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
        assert_eq!(report.records_lost(), 0, "{report:?}");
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
            let (log, _) = file_named(report, name);
            let Some(named) = log.name.as_ref() else {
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
                .files()
                .find(|file| file.file_name.starts_with(name))
                .unwrap_or_else(|| panic!("{name}: {names:?}"))
                .sources
        };
        let system_log = sources("System_WIN-P4SIAA0SQCO");
        assert!(system_log.lone_record > 0, "{system_log:?}");
        assert!(system_log.chunk > 0, "{system_log:?}");
        let compressed: u64 = report.files().map(|f| f.sources.compressed_chunk).sum();
        assert!(compressed > 0, "{report:?}");
        if recover {
            let slack: u64 = report.files().map(|f| f.sources.slack).sum();
            assert!(slack > 0, "{report:?}");
        }
        // Each record was found in the carve alone.
        for file in report.files() {
            assert_eq!(file.found_in.carve_only, file.records, "{file:?}");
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
fn a_damaged_chunk_header_is_one_chunk_error_even_when_its_records_are_rebuilt() {
    let log = fixtures::log_with_damaged_chunk_header();
    for (recover, validate, expected) in [(false, false, 0), (true, true, 0), (true, false, 86)] {
        let rebuilt = rebuild_evtx(log.clone())
            .recover_records(recover)
            .validate_checksums(validate)
            .write_to_memory()
            .unwrap();
        let report = &rebuilt.report;
        check_balance(report);
        assert_eq!(report.unreadable_chunks(), 1);
        assert_eq!(report.records_lost(), 0);
        assert!(report.is_incomplete());
        assert_eq!(report.inputs[0].written, expected);
        let recovered: u64 = report.files().map(|file| file.sources.slack).sum();
        assert_eq!(recovered, expected);
        if expected == 0 {
            assert!(rebuilt.files.is_empty());
        } else {
            let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
            let ids: Vec<_> = files.into_values().flatten().map(|(id, _)| id).collect();
            assert_eq!(ids, (92..=177).collect::<Vec<_>>());
        }
    }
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
            let rebuilt = rebuild_evtx(log.clone())
                .recover_records(recover)
                .write_to_memory()
                .unwrap();
            let report = &rebuilt.report;
            check_balance(report);
            checked += expected.len();
            let input = &report.inputs[0];
            assert!(
                matches!(
                    input.kind,
                    InputKind::Evtx {
                        damaged_file_header: false,
                        ..
                    }
                ),
                "{name}"
            );
            assert_eq!(
                errors,
                input.losses.unreadable + input.unreadable_chunks,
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
                report.records_lost(),
                input.losses.unreadable,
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
    let (_, log_report) = file_named(&rebuilt.report, "Security_WIN-03DLIIOFRRA.evtx");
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
        let (previous, next) = (gap.previous, gap.next);
        assert!(records.contains_key(&previous.event_record_id));
        assert!(records.contains_key(&next.event_record_id));
        assert_eq!(previous.event_record_id, gap.ids().start() - 1);
        assert_eq!(next.event_record_id, gap.ids().end() + 1);
        assert!(previous.timestamp <= next.timestamp);
    }
    let json = serde_json::to_value(&rebuilt.report).unwrap();
    let file = &json["logs"][1]["files"][0];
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
    let missing: u64 = log_report.missing.iter().map(|gap| gap.count).sum();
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
    let reassembled = carved
        .chunk_origins()
        .filter(|origin| match origin {
            ChunkOrigin::Carved(chunk) => chunk.is_reassembled(),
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
    for file in rebuilt.report.files() {
        assert!(file.missing.is_empty(), "{}", file.file_name);
        assert_eq!(file.sources.lone_record, 0, "{}", file.file_name);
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
    assert_eq!(report.records_lost(), 0);
    assert!(report.duplicates() > 0, "{report:?}");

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
            .filter(|(name, _)| file_named(report, name).1.generation.get() == n)
            .flat_map(|(_, records)| records.clone())
            .collect();
        records.sort();
        records
    };
    // The log as it was, whole; and the later generation's records.
    let original: Vec<(u64, String)> = json_by_id(EvtxParser::from_buffer(log.clone()).unwrap())
        .into_iter()
        .collect();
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
    let (log, first) = file_named(report, "Security_WIN-03DLIIOFRRA.evtx");
    let (_, second) = file_named(report, "Security_WIN-03DLIIOFRRA_gen2.evtx");
    assert_eq!(log.generations, 2);
    assert_eq!(log.files.len(), 2);
    assert_eq!((first.generation.get(), second.generation.get()), (1, 2));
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
fn a_rebuild_keeps_a_header_time_past_the_last_timestamp() {
    let log = sample("new-user-security.evtx");
    let log = with_header_time(&log, 3, u64::MAX);
    let rebuilt = rebuild_evtx(log).write_to_memory().unwrap();
    check_balance(&rebuilt.report);
    let file: Vec<_> = rebuilt.report.files().collect();
    assert_eq!(file.len(), 1);
    assert_eq!(file[0].records, 4);
    assert_eq!(file[0].last.timestamp, Timestamp::MAX);

    // The file holds the time as the log did, not the one in the report.
    let chunk = chunks_of(&rebuilt.files[0].bytes)[0];
    let last = records_in(chunk)[3].start;
    assert_eq!(u64_at(chunk, last + 16), u64::MAX);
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
    let report = rebuild_evtx(log.clone())
        .write_to(&OutputDir::new(&out))
        .unwrap();
    assert_eq!(report.files().count(), records.len(), "{report:?}");
    // Everything is in the directory, one file for each log, and the report.
    assert!(out.join(evtx::rebuild::REPORT_FILE_NAME).is_file());
    let written: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name() != evtx::rebuild::REPORT_FILE_NAME)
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
            .logs
            .iter()
            .any(|l| l.name.as_ref().unwrap().computer == "..\\..\\x")
    );

    // A second run refuses to write over the files, unless told to.
    let failure = rebuild_evtx(log.clone())
        .write_to(&OutputDir::new(&out))
        .unwrap_err();
    assert_eq!(failure.report.files().count(), 0, "{failure:?}");
    rebuild_evtx(log)
        .write_to(&OutputDir::new(&out).on_existing(OnExisting::Replace))
        .unwrap();
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), records.len() + 1);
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
    let rebuilt = rebuild_carve(&mut carved).write_to_memory().unwrap();
    let report = &rebuilt.report;
    check_balance(report);
    assert_eq!(report.records_lost(), 0, "{report:?}");
    let named = report.logs.iter().filter(|l| l.name.is_some()).count();
    assert_eq!(named, 4096);
    let unknown = report.logs.iter().find(|l| l.name.is_none()).unwrap();
    let records: u64 = unknown.files.iter().map(|f| f.records).sum();
    assert_eq!(records, 6000 - 4096);
    // Those records named a log: the report says why they are in the unknown log's file.
    assert_eq!(unknown.past_log_limit, 6000 - 4096);
    assert_eq!(rebuilt.files.len(), report.files().count());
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
    let mut carved = CarvedEvtx::new(Cursor::new(&image)).unwrap();
    let report = rebuild_carve(&mut carved).write_to_memory().unwrap().report;
    check_balance(&report);
    assert_eq!(report.files().count(), 128);
    let written: u64 = report.files().map(|f| f.records).sum();
    let over = report.inputs[0].losses.over_file_limit;
    assert_eq!(written + over, 3000);
    assert_eq!(over, 3000 - 1280);
    assert_eq!(report.records_lost(), over);

    // A verbose rebuild summarizes the loss instead of printing thousands of warnings.
    #[cfg(feature = "evtx_dump")]
    {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("image.bin");
        std::fs::write(&source, &image).unwrap();
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_evtx_dump"))
            .args(["rebuild", "-v", "--from-raw"])
            .arg(source)
            .arg("-o")
            .arg(dir.path().join("logs"))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        let warnings = String::from_utf8_lossy(&output.stderr);
        assert_eq!(warnings.matches("128 generations").count(), 1);
        assert!(warnings.contains(&format!("{over} left out")));
    }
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
    let rebuilt = rebuild_evtx(log)
        .ansi_codec(ansi)
        .write_to_memory()
        .unwrap();
    check_balance(&rebuilt.report);
    let files = parse_files(&rebuilt, ansi);
    let got: Vec<_> = files.into_values().flatten().collect();
    if rebuilt.report.records_lost() == 0 {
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
        assert_eq!(report.files().count(), 1);
        assert_eq!(report.logs[0].name, None);
        assert_eq!(report.logs[0].files[0].file_name, "unknown-log.evtx");
        assert_eq!(report.logs[0].past_log_limit, 0);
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
    let name = report.logs[0].name.as_ref().unwrap();
    assert_eq!(name.computer, "PC-\u{410}");
    assert_eq!(
        report.logs[0].files[0].file_name,
        "Security_PC-\u{410}.evtx"
    );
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
    assert_eq!(report.inputs[0].losses.not_rewritten, 1, "{report:?}");
    assert!(records.is_empty());
}

/// The record headers the chunk renderer writes for the CLI in XML or JSON.
fn chunk_banners(log: &[u8], settings: &ParserSettings, json: bool) -> Vec<String> {
    let mut parser = EvtxParser::from_buffer(log.to_vec())
        .unwrap()
        .with_configuration(settings.clone().num_threads(1));
    let mut banners = Vec::new();
    let mut collect = |chunk: evtx::RenderedChunk| {
        let text = String::from_utf8(chunk.data).unwrap();
        banners.extend(
            text.lines()
                .filter(|line| line.starts_with("Record "))
                .map(str::to_owned),
        );
    };
    if json {
        parser.chunks_json_bytes(true).for_each(&mut collect);
    } else {
        parser.chunks_xml_bytes(true).for_each(&mut collect);
    }
    banners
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

/// A log whose record 1 is live. In the chunk's slack, record 2 claims the bytes of record 3
/// too, and fails to render when `bad`.
fn log_with_record_inside_slack(bad: bool) -> Vec<u8> {
    let mut log = synthetic_evtx_records(3, |i, binxml| {
        record_that_may_not_render(binxml, bad && i == 1)
    });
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
    log
}

type Ids = Vec<(u64, bool)>;

/// The (ID, recovered) pairs that a `serialized_records` callback rendering each record to
/// JSON sees and yields, when it returns an error for record `reject`.
fn seen_and_yielded(log: &[u8], reject: Option<u64>) -> (Ids, Ids) {
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let callback_seen = seen.clone();
    let settings = ParserSettings::new().recover_records(true);
    let mut parser = EvtxParser::from_buffer(log.to_vec())
        .unwrap()
        .with_configuration(settings);
    let yielded = parser
        .serialized_records(move |record| {
            let record = record?;
            let id = (record.event_record_id, record.recovered);
            callback_seen.lock().unwrap().push(id);
            if Some(id.0) == reject {
                return Err(evtx::err::EvtxError::CalculationError("rejected".into()));
            }
            record.into_json().map(|_| id)
        })
        .map(Result::unwrap)
        .collect();
    let seen = seen.lock().unwrap().clone();
    (seen, yielded)
}

#[test]
fn records_inside_slack_noise_are_rebuilt_as_they_are_printed() {
    // Record 2 fails to render: the parser carves record 3 from inside it, and so must the
    // rebuild.
    let log = log_with_record_inside_slack(true);
    let settings = ParserSettings::new().recover_records(true);
    for json in [false, true] {
        let banners = chunk_banners(&log, &settings, json);
        assert_eq!(banners, ["Record 1", "Record 3 (recovered)"], "json {json}");
    }
    let mut parser = EvtxParser::from_buffer(log.clone())
        .unwrap()
        .with_configuration(settings.clone());
    let id = |record: evtx::err::Result<evtx::SerializedEvtxRecord<String>>| {
        let record = record.unwrap();
        (record.event_record_id, record.recovered)
    };
    let expected = [(1, false), (3, true)];
    assert_eq!(parser.records().map(id).collect::<Vec<_>>(), expected);
    assert_eq!(parser.records_json().map(id).collect::<Vec<_>>(), expected);
    assert_eq!(seen_and_yielded(&log, None).1, expected);

    let rebuilt = rebuild_evtx(log)
        .recover_records(true)
        .write_to_memory()
        .unwrap();
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    let ids: Vec<u64> = files.values().flatten().map(|(id, _)| *id).collect();
    assert_eq!(ids, [1, 3], "{:?}", rebuilt.report);
    assert_eq!(rebuilt.report.records_lost(), 0);
}

#[test]
fn a_callback_that_rejects_a_recovered_record_gets_the_records_inside_it() {
    // Record 2 renders. Accepted, it hides record 3; rejected, record 3 is carved from inside.
    let log = log_with_record_inside_slack(false);
    let (seen, yielded) = seen_and_yielded(&log, None);
    assert_eq!(seen, [(1, false), (2, true)]);
    assert_eq!(yielded, seen);
    let (seen, yielded) = seen_and_yielded(&log, Some(2));
    assert_eq!(seen, [(1, false), (2, true), (3, true)]);
    assert_eq!(yielded, [(1, false), (3, true)]);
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
    let printed = chunk_banners(&log, &ParserSettings::new(), false);
    let rebuilt = rebuild_evtx(log).write_to_memory().unwrap();
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    assert_eq!(files.keys().collect::<Vec<_>>(), ["Security_pc.evtx"]);
    let rebuilt: Vec<_> = files["Security_pc.evtx"]
        .iter()
        .map(|(id, _)| format!("Record {id}"))
        .collect();
    assert!(printed.len() > 150);
    assert_eq!(rebuilt, printed);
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
    let rebuilt = rebuild_carve(&mut carved).write_to_memory().unwrap();
    let report = &rebuilt.report;
    check_balance(report);
    assert_eq!(report.inputs[0].losses.unreadable, 0, "{report:?}");
    assert_eq!(report.inputs[0].losses.not_rewritten, 60, "{report:?}");
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    let ids: Vec<u64> = files.values().flatten().map(|(id, _)| *id).collect();
    assert_eq!(ids, [61], "{report:?}");
}

#[test]
fn a_rebuild_that_stops_leaves_no_file_that_looks_like_a_log() {
    // The source can be read once, and 8 chunks more: the rebuild stops while it writes the
    // log of `WIN-03DLIIOFRRA`.
    let rebuild = || {
        let log = sample("security.evtx");
        let source = FailsAfter {
            limit: log.len() + 8 * EVTX_CHUNK_SIZE,
            inner: Cursor::new(log),
            read: 0,
        };
        Rebuild::new().evtx(EvtxInput::from_reader("failing disk", source))
    };
    let dir = tempfile::tempdir().unwrap();
    let failure = rebuild().write_to(&OutputDir::new(dir.path())).unwrap_err();
    assert!(
        matches!(&failure.kind, RebuildErrorKind::ReadInput { input, .. } if input == "failing disk"),
        "{failure:?}"
    );
    // The failure names the files that it completed.
    let completed: Vec<&str> = failure
        .report
        .files()
        .map(|file| file.file_name.as_str())
        .collect();
    assert_eq!(completed, ["Security_37L4247F27-25.evtx"]);
    // The logs written before are whole; the one being written is not there. The report is,
    // with the error.
    let mut left: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(
        left,
        [
            "Security_37L4247F27-25.evtx",
            evtx::rebuild::REPORT_FILE_NAME
        ]
    );
    let json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join(&left[1])).unwrap()).unwrap();
    let error = json["error"].as_str().unwrap();
    assert!(error.contains("failing disk"), "{error}");
    assert!(error.contains("the disk is gone"), "{error}");
    assert_eq!(json["incomplete"], true, "{json}");
    assert_eq!(serde_json::to_value(&failure.report).unwrap(), json);
    assert_eq!(json["logs"].as_array().unwrap().len(), 1, "{json}");
    let file = std::fs::read(dir.path().join(&left[0])).unwrap();
    check_evtx_file(&left[0], &file);

    let memory = rebuild().write_to_memory().unwrap_err();
    assert!(memory.report.is_incomplete());
    assert_eq!(memory.report, failure.report);
    assert_eq!(memory.files.len(), 1);
    assert_eq!(memory.files[0].bytes, file);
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
    let rebuilt = rebuild_carve(&mut carved).write_to_memory().unwrap();
    let report = &rebuilt.report;
    check_balance(report);
    assert_eq!(report.logs.len(), 1);
    let log = &report.logs[0];
    assert_eq!(log.generations_not_written, 1, "{report:?}");
    assert_eq!(report.inputs[0].losses.not_rewritten, 2);
    assert_eq!(report.files().count(), 1);
    let file = &log.files[0];
    assert_eq!(file.file_name, "Security_pc.evtx");
    assert_eq!((file.generation.get(), log.generations), (1, 1));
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
    assert_eq!(carved.lone_records()[0].chunk, None);
    let report = rebuild_carve(&mut carved).write_to_memory().unwrap().report;
    check_balance(&report);
    assert_eq!(report.inputs[0].records, 1, "{report:?}");
    assert_eq!(
        report.inputs[0].losses.lone_records.too_large, 1,
        "{report:?}"
    );
    assert_eq!(report.records_lost(), 1, "{report:?}");
    assert!(report.is_incomplete());
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["records_lost"], 1, "{json}");
    assert_eq!(json["incomplete"], true, "{json}");
    assert_eq!(
        json["inputs"][0]["losses"]["lone_records"]["too_large"], 1,
        "{json}"
    );
}

#[test]
fn a_carve_s_rebuild_says_which_records_came_from_compressed_chunks() {
    // Every rebuild of a carve counts the chunks that it decoded from LZNT1 data as such.
    let image =
        std::fs::read(samples_dir().join("ntfs_compressed/post-Security_c512.bin")).unwrap();
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let report = rebuild_carve(&mut carved).write_to_memory().unwrap().report;
    assert!(report.files().count() > 0);
    for file in report.files() {
        assert_eq!(file.sources.chunk, 0, "{file:?}");
        assert_eq!(file.sources.compressed_chunk, file.records, "{file:?}");
    }
    assert!(matches!(report.inputs[0].kind, InputKind::Carve { .. }));
}

#[test]
fn records_found_in_several_inputs_come_out_once() {
    // A log, and a carve of an image that holds the same log: each record comes out once, and
    // each file says how many of its records each input gave.
    let log = sample("post-Security.evtx");
    let mut image = noise(1000, 1);
    image.extend_from_slice(&log[4096..]);
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let alone = rebuild_evtx(log.clone()).write_to_memory().unwrap();
    let both = Rebuild::new()
        .evtx(EvtxInput::from_reader("log", Cursor::new(log)))
        .carve(CarveInput::new("image", &mut carved))
        .write_to_memory()
        .unwrap();
    let report = &both.report;
    check_balance(report);
    assert_eq!(report.inputs.len(), 2);
    assert_eq!(report.inputs[0].records, report.inputs[1].records);
    assert!(matches!(report.inputs[0].kind, InputKind::Evtx { .. }));
    assert!(matches!(report.inputs[1].kind, InputKind::Carve { .. }));
    assert_eq!(
        (
            report.inputs[0].label.as_str(),
            report.inputs[1].label.as_str()
        ),
        ("log", "image")
    );
    assert_eq!(report.duplicates(), report.inputs[1].records, "{report:?}");
    assert_eq!(
        parse_files(&both, encoding_rs::WINDOWS_1252),
        parse_files(&alone, encoding_rs::WINDOWS_1252)
    );
    for file in report.files() {
        // Every record was found in both kinds of input.
        assert_eq!(file.found_in.both, file.records, "{file:?}");
        // The first input gave every record, and the second none that it did not have.
        let counts: Vec<(usize, u64)> = file
            .from_inputs
            .iter()
            .map(|input| (input.input, input.records))
            .collect();
        assert_eq!(counts, [(0, file.records)], "{}", file.file_name);
    }
}

/// A separate carve of the very same record, without the chunk's template definitions.
/// An unresolved nested instance is enough to make its rendered XML different.
#[test]
fn an_isolated_copy_counts_toward_the_complete_log() {
    for (name, offset) in [
        ("new-user-security.evtx", 6912),
        ("Security_short_selected.evtx", 6880),
        ("Microsoft-Windows-HelloForBusiness%4Operational.evtx", 6256),
    ] {
        let bytes = sample(name);
        let size = u32_at(&bytes, offset + 4) as usize;
        let record = &bytes[offset..offset + size];
        let alone = rebuild_evtx(bytes.clone()).write_to_memory().unwrap();
        for (reverse, threads) in [(false, 1), (true, 2)] {
            let mut carved = CarvedEvtx::new(Cursor::new(record)).unwrap();
            let original = carved.lone_records().to_vec();
            assert!(original[0].has_synthetic_template());
            let image = CarveInput::new("image", &mut carved);
            let log = EvtxInput::from_reader(name, Cursor::new(&bytes));
            let both = if reverse {
                Rebuild::new().carve(image).evtx(log)
            } else {
                Rebuild::new().evtx(log).carve(image)
            }
            .threads(threads)
            .write_to_memory()
            .unwrap();
            let report = &both.report;
            check_balance(report);
            let input = &report.inputs[usize::from(!reverse)];
            assert_eq!(
                (input.records, input.written, input.duplicates),
                (1, 0, 1),
                "{name}: {report:?}"
            );
            assert!(matches!(
                input.kind,
                InputKind::Carve {
                    unreadable_bytes: 0,
                    ..
                }
            ));
            assert_eq!(carved.lone_records()[0].offset, 0);
            assert_eq!(
                report.files().map(|file| file.found_in.both).sum::<u64>(),
                1
            );
            assert_eq!(
                parse_files(&both, encoding_rs::WINDOWS_1252),
                parse_files(&alone, encoding_rs::WINDOWS_1252)
            );
            assert_eq!(report.logs.len(), alone.report.logs.len());
            assert!(report.logs.iter().all(|log| !log.files.is_empty()));
            assert_eq!(carved.lone_records(), original);
        }
    }
}

#[test]
fn multiple_isolated_copies_must_agree_with_the_templates_the_carve_found() {
    let log = sample("Microsoft-Windows-HelloForBusiness%4Operational.evtx");
    // Put records 2 and 3 before record 1, which supplies the outer definition
    // but defines a different nested template. Neither copy has a known base.
    let copies = &log[6256..7056];
    let mut donor = log[4608..6256].to_vec();
    let nested = u32_at(copies, 375 + 6) as usize - EVTX_CHUNK_HEADER_SIZE;
    donor[nested - 8] ^= 1;
    donor[nested + 4] ^= 1;
    for conflict in [false, true] {
        if conflict {
            // The same short ID and rendering, but a different full GUID.
            let outer = u32_at(copies, 34) as usize - EVTX_CHUNK_HEADER_SIZE;
            donor[outer + 4 + 15] ^= 1;
        }
        let mut carved = CarvedEvtx::new(Cursor::new([copies, &donor].concat())).unwrap();
        let lone = carved.lone_records();
        assert_eq!(lone.len(), 3, "{lone:?}");
        for copy in &lone[..2] {
            assert_eq!(copy.chunk, Some(0));
            assert!(!copy.template.is_synthetic());
            assert!(copy.nested_templates[0].is_synthetic());
        }
        let result = Rebuild::new()
            .evtx(EvtxInput::from_reader("log", Cursor::new(&log)))
            .carve(CarveInput::new("image", &mut carved))
            .write_to_memory()
            .unwrap();
        let report = &result.report;
        check_balance(report);
        assert!(!report.is_incomplete(), "{report:?}");
        assert_eq!(
            report.inputs[1].written,
            if conflict { 2 } else { 0 },
            "{report:?}"
        );
    }
}

/// Record 2 uses an external template both for the event and for its nested EventData.
#[test]
fn an_isolated_copy_needs_one_unambiguous_template_context() {
    let log = sample("Microsoft-Windows-HelloForBusiness%4Operational.evtx");
    let record = &log[6256..6656];
    let nested = EVTX_FILE_HEADER_SIZE + u32_at(record, 375 + 6) as usize;
    let mut guid = log.clone();
    // A different GUID with the same short ID. The XML still matches.
    guid[nested + 4 + 15] ^= 1;
    // Same GUID, different definition. The event's bytes are still identical.
    let mut definition = log.clone();
    let at = nested + 24 + 23;
    assert_eq!(definition[at..at + 2], *b"E\0");
    definition[at] = b'X';
    let hash = name_hash("XventData".encode_utf16());
    definition[at - 4..at - 2].copy_from_slice(&hash.to_le_bytes());

    let root = EVTX_FILE_HEADER_SIZE + u32_at(record, 34) as usize;
    let end = root + 24 + u32_at(&log, root + 20) as usize;
    // The nested EventData element cannot render as the UserID attribute.
    let mut bad_attribute = log.clone();
    assert_eq!(&bad_attribute[end - 12..end - 8], &[0x0e, 12, 0, 0x13]);
    bad_attribute[end - 12..end - 8].copy_from_slice(&[0x0d, 17, 0, 0x21]);
    // An invalid token makes the definition fail even before rendering.
    let mut bad_token = log.clone();
    bad_token[root + 24 + 4] = 0xff;

    for (other, unreadable) in [
        (guid, false),
        (definition, false),
        (bad_attribute, true),
        (bad_token, true),
    ] {
        for (first, last) in [(&log, &other), (&other, &log)] {
            let result = Rebuild::new()
                .evtx(EvtxInput::from_reader("first", Cursor::new(first)))
                .carve(CarveInput::from_fn("image", || {
                    CarvedEvtx::new(Cursor::new(record))
                }))
                .evtx(EvtxInput::from_reader("last", Cursor::new(last)))
                .write_to_memory()
                .unwrap();
            let report = &result.report;
            check_balance(report);
            assert_eq!(report.is_incomplete(), unreadable, "{report:?}");
            assert_eq!(
                report.inputs.iter().any(|i| i.losses.unreadable > 0),
                unreadable
            );
            assert_eq!(report.inputs[1].written, 1, "{report:?}");
            let files = parse_files(&result, encoding_rs::WINDOWS_1252);
            assert!(files["unknown-log.evtx"][0].1.contains("UnknownTemplate"));
        }
    }
}

#[test]
fn the_same_id_time_and_scalar_values_do_not_prove_a_copy() {
    let log = sample("new-user-security.evtx");
    let mut record = log[6912..9160].to_vec();
    // Change a value inside the nested BinXML only.
    let at = record.windows(4).rposition(|w| w == b"%\0%\0").unwrap();
    record[at] = b'#';
    let result = rebuild_evtx(log)
        .carve(CarveInput::from_fn("image", || {
            CarvedEvtx::new(Cursor::new(record))
        }))
        .write_to_memory()
        .unwrap();
    let report = &result.report;
    check_balance(report);
    assert_eq!(report.inputs[1].written, 1, "{report:?}");
    assert_eq!(report.duplicates(), 0);
    let files = parse_files(&result, encoding_rs::WINDOWS_1252);
    assert!(files["unknown-log.evtx"][0].1.contains("UnknownTemplate"));
}

#[test]
fn a_lone_record_that_the_parser_cannot_build_is_counted() {
    // A lone record whose GUID value has 3 bytes: the carve writes it into a chunk, and the
    // parser fails to build it. The rebuild counts it as lost.
    let mut image = noise(1000, 3);
    image.extend(crafted_record(
        8,
        &crafted_instance(0x1234, 600, &[], &[(0x0f, vec![1, 2, 3])]),
    ));
    image.extend(noise(1000, 4));
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    assert_eq!(carved.lone_records().len(), 1);
    let report = rebuild_carve(&mut carved).write_to_memory().unwrap().report;
    check_balance(&report);
    let input = &report.inputs[0];
    assert_eq!(input.records, 1, "{report:?}");
    assert_eq!(input.losses.unreadable, 1, "{report:?}");
    assert_eq!(report.records_lost(), 1);
    assert!(report.is_incomplete());
}

#[test]
fn a_rebuild_says_which_kinds_of_input_contained_each_record() {
    // A copy of a log with its file header lost and only its first 3 chunks, and a carve of
    // the log's chunks from the third on: the records of chunks 0 and 1 are in the EVTX input
    // only, those of chunk 2 in both, the rest in the carve only.
    let log = sample("security.evtx");
    let chunks = chunks_of(&log);
    let mut damaged = vec![0xee; EVTX_FILE_HEADER_SIZE];
    for chunk in &chunks[..3] {
        damaged.extend_from_slice(chunk);
    }
    let mut image = noise(1000, 9);
    for chunk in &chunks[2..] {
        image.extend_from_slice(chunk);
    }
    let mut carved = CarvedEvtx::with_options(
        Cursor::new(image),
        CarveOptions::new().scan(Scan::ChunksOnly),
    )
    .unwrap();
    let rebuilt = Rebuild::new()
        .evtx(EvtxInput::from_reader("damaged copy", Cursor::new(damaged)))
        .carve(CarveInput::new("image", &mut carved))
        .write_to_memory()
        .unwrap();
    let report = &rebuilt.report;
    check_balance(report);
    assert!(!report.is_incomplete(), "{report:?}");
    let (evtx, carve) = (&report.inputs[0], &report.inputs[1]);
    assert!(matches!(
        evtx.kind,
        InputKind::Evtx {
            damaged_file_header: true,
            ..
        }
    ));
    assert!(matches!(
        carve.kind,
        InputKind::Carve {
            unreadable_bytes: 0,
            ..
        }
    ));
    let in_chunks = |range: std::ops::Range<usize>| -> u64 {
        chunks[range]
            .iter()
            .map(|chunk| records_in(chunk).len() as u64)
            .sum()
    };
    assert_eq!(evtx.records, in_chunks(0..3));
    assert_eq!(carve.records, in_chunks(2..chunks.len()));
    assert_eq!(carve.duplicates, in_chunks(2..3));

    let mut found = evtx::rebuild::FoundIn::default();
    for log in &report.logs {
        let total = log.found_in();
        found.evtx_only += total.evtx_only;
        found.carve_only += total.carve_only;
        found.both += total.both;
    }
    assert_eq!(found.evtx_only, in_chunks(0..2));
    assert_eq!(found.both, in_chunks(2..3));
    assert_eq!(found.carve_only, in_chunks(3..chunks.len()));

    // The first chunk in the image is the shared one. Keep the actual byte range
    // available on the carve after rebuilding.
    let Some(ChunkOrigin::Carved(shared)) = carved.chunk_origin(0) else {
        panic!("missing carved chunk");
    };
    assert_eq!(shared.offset, 1000);
    assert_eq!(shared.extents, &[1000..1000 + EVTX_CHUNK_SIZE as u64]);

    // The same as JSON.
    let json = serde_json::to_value(report).unwrap();
    assert_eq!(json["inputs"][0]["kind"], "evtx", "{json}");
    assert_eq!(json["inputs"][0]["damaged_file_header"], true, "{json}");
    assert!(
        json["inputs"][0].get("unreadable_bytes").is_none(),
        "{json}"
    );
    assert_eq!(json["inputs"][1]["kind"], "carve", "{json}");
    assert!(
        json["inputs"][1].get("damaged_file_header").is_none(),
        "{json}"
    );
    assert_eq!(json["inputs"][1]["unreadable_bytes"], 0, "{json}");
    assert_eq!(json["inputs"][1]["searches_stopped"], 0, "{json}");
    assert!(
        json["inputs"][0].get("searches_stopped").is_none(),
        "{json}"
    );
    assert_eq!(json["inputs"][1]["duplicates"], found.both, "{json}");
    assert!(json["logs"][0]["files"][0]["found_in"]["evtx_only"].is_u64());
}

#[test]
fn an_input_that_cannot_be_opened_is_lost_alone() {
    let log = sample("post-Security.evtx");
    let rebuilt = Rebuild::new()
        .evtx(EvtxInput::open_with("gone", || {
            Err::<Cursor<Vec<u8>>, _>(std::io::Error::other("the disk is gone"))
        }))
        .evtx(EvtxInput::from_reader("log", Cursor::new(log.clone())))
        .write_to_memory()
        .unwrap();
    let report = &rebuilt.report;
    check_balance(report);
    assert!(
        report.inputs[0]
            .error
            .as_ref()
            .unwrap()
            .contains("the disk is gone")
    );
    assert_eq!(report.inputs[0].records, 0);
    assert!(report.inputs[1].error.is_none());
    assert!(report.error.is_none());
    assert!(serde_json::to_value(report).unwrap().get("error").is_none());
    assert!(report.is_incomplete());
    assert_eq!(report.records_lost(), 0);
    let alone = rebuild_evtx(log).write_to_memory().unwrap();
    assert_eq!(
        parse_files(&rebuilt, encoding_rs::WINDOWS_1252),
        parse_files(&alone, encoding_rs::WINDOWS_1252)
    );
}

#[test]
fn a_reader_that_fails_to_start_is_closed_before_the_next_input() {
    use std::io::{self, Read, Seek, SeekFrom};

    struct NoLength(Counted);

    impl Read for NoLength {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Seek for NoLength {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            match pos {
                SeekFrom::End(_) => Err(io::Error::other("no length")),
                _ => self.0.seek(pos),
            }
        }
    }

    let open = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut rebuild = Rebuild::new();
    for _ in 0..2 {
        rebuild = rebuild.evtx(EvtxInput::open_with("no length", || {
            assert_eq!(open.get(), 0, "the previous failed reader is still open");
            open.set(open.get() + 1);
            Ok(NoLength(Counted {
                inner: Cursor::new(vec![0; EVTX_FILE_HEADER_SIZE].into()),
                open: open.clone(),
            }))
        }));
    }
    let report = rebuild.write_to_memory().unwrap().report;
    assert_eq!(report.inputs_not_read(), 2);
    assert!(
        report
            .inputs
            .iter()
            .all(|input| input.error.as_deref().unwrap().contains("no length"))
    );
    assert_eq!(open.get(), 0);
}

#[test]
fn an_input_is_closed_before_the_sixty_fifth_is_reopened() {
    // Give each log a distinct name so that deduplication keeps a record from every input.
    let open = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut rebuild = Rebuild::new();
    for n in 0..65 {
        let open = open.clone();
        let name = format!("pc-{n}");
        let log: std::sync::Arc<[u8]> = log_naming(&[(&name, "Security")]).into();
        rebuild = rebuild.evtx(EvtxInput::open_with(name, move || {
            assert!(open.get() < 64, "the next open would exceed the limit");
            open.set(open.get() + 1);
            Ok(Counted {
                inner: Cursor::new(log.clone()),
                open: open.clone(),
            })
        }));
    }
    let rebuilt = rebuild.write_to_memory().unwrap();
    assert_eq!(rebuilt.files.len(), 65);
    assert_eq!(open.get(), 0);
}

#[test]
fn many_inputs_that_open_themselves_are_not_all_held_open() {
    // 300 copies of a log, each opened when it is read: they are rebuilt as one copy is, and
    // at most 64 are open at once.
    use std::cell::Cell;
    use std::rc::Rc;
    let log: std::sync::Arc<[u8]> = sample("security.evtx").into();
    let (open, most, opened) = (
        Rc::new(Cell::new(0)),
        Rc::new(Cell::new(0)),
        Rc::new(Cell::new(0)),
    );
    let mut rebuild = Rebuild::new();
    for n in 0..300 {
        let (log, open, most, opened) = (log.clone(), open.clone(), most.clone(), opened.clone());
        rebuild = rebuild.evtx(EvtxInput::open_with(format!("copy {n}"), move || {
            open.set(open.get() + 1);
            most.set(most.get().max(open.get()));
            opened.set(opened.get() + 1);
            Ok(Counted {
                inner: Cursor::new(log.clone()),
                open: open.clone(),
            })
        }));
    }
    let rebuilt = rebuild.write_to_memory().unwrap();
    let report = &rebuilt.report;
    check_balance(report);
    assert_eq!(open.get(), 0);
    assert!(most.get() <= 64, "{}", most.get());
    assert!(opened.get() >= 300);
    let records = report.inputs[0].records;
    assert_eq!(report.duplicates(), 299 * records);
    assert_eq!(report.inputs[17].label, "copy 17");
    let alone = rebuild_evtx(log.to_vec()).write_to_memory().unwrap();
    assert_eq!(
        parse_files(&rebuilt, encoding_rs::WINDOWS_1252),
        parse_files(&alone, encoding_rs::WINDOWS_1252)
    );
}

#[test]
fn a_rebuild_with_no_inputs_writes_an_empty_report() {
    let rebuilt = Rebuild::new().write_to_memory().unwrap();
    assert!(rebuilt.files.is_empty());
    assert_eq!(rebuilt.report, RebuildReport::default());
    assert!(!rebuilt.report.is_incomplete());
    let dir = tempfile::tempdir().unwrap();
    let report = Rebuild::new()
        .write_to(&OutputDir::new(dir.path()))
        .unwrap();
    assert!(report.logs.is_empty());
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(names, [evtx::rebuild::REPORT_FILE_NAME]);
}

#[test]
fn a_rebuild_into_a_directory_with_a_report_fails_before_it_reads_anything() {
    let dir = tempfile::tempdir().unwrap();
    let report_path = dir.path().join(evtx::rebuild::REPORT_FILE_NAME);
    std::fs::write(&report_path, b"an earlier report").unwrap();
    let opened = std::rc::Rc::new(std::cell::Cell::new(false));
    let was_opened = opened.clone();
    let failure = Rebuild::new()
        .evtx(EvtxInput::open_with("log", move || {
            was_opened.set(true);
            Ok(Cursor::new(sample("post-Security.evtx")))
        }))
        .write_to(&OutputDir::new(dir.path()))
        .unwrap_err();
    assert!(
        matches!(&failure.kind, RebuildErrorKind::Write { path, .. } if *path == report_path),
        "{failure:?}"
    );
    assert!(!opened.get());
    assert!(failure.report.is_incomplete());
    assert!(failure.report.inputs.is_empty());
    assert_eq!(std::fs::read(&report_path).unwrap(), b"an earlier report");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn a_report_hard_link_to_an_input_is_never_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.evtx");
    let report_path = dir.path().join(evtx::rebuild::REPORT_FILE_NAME);
    let log = sample("new-user-security.evtx");
    std::fs::write(&input, &log).unwrap();
    std::fs::hard_link(&input, &report_path).unwrap();
    let out = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
    let failure = Rebuild::new()
        .evtx(EvtxInput::from_path(&input))
        .write_to(&out)
        .unwrap_err();
    assert!(matches!(&failure.kind, RebuildErrorKind::Write { path, .. } if path == &report_path));
    assert!(failure.report.inputs.is_empty());
    let out = out.protect([input]);
    assert!(out.prepare_report(evtx::rebuild::REPORT_FILE_NAME).is_err());
    assert_eq!(std::fs::read(report_path).unwrap(), log);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn an_application_can_write_one_combined_report_even_after_a_failure() {
    for conflict in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path());
        let save = out.prepare_report("summary.json").unwrap();
        assert!(!dir.path().join("summary.json").exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        if conflict {
            std::fs::write(dir.path().join("Security_John-PC.evtx"), b"other").unwrap();
        }
        let result = rebuild_evtx(sample("post-Security.evtx")).write_logs_to(&out);
        assert_eq!(result.is_err(), conflict);
        let report = result.as_ref().unwrap_or_else(|err| &err.report);
        assert_eq!(report.is_incomplete(), conflict);
        assert_eq!(report.error.is_some(), conflict);
        assert!(report.files().next().is_some());
        for file in report.files() {
            check_evtx_file(
                &file.file_name,
                &std::fs::read(dir.path().join(&file.file_name)).unwrap(),
            );
        }
        let combined = serde_json::json!({"recover": {}, "rebuild": report});
        let path = save.write_json(&combined).unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(saved, combined);
        assert!(!dir.path().join(evtx::rebuild::REPORT_FILE_NAME).exists());
    }
}

#[test]
fn a_report_that_arrives_during_recovery_is_not_replaced() {
    for policy in [OnExisting::Fail, OnExisting::Replace] {
        let dir = tempfile::tempdir().unwrap();
        let out = OutputDir::new(dir.path()).on_existing(policy);
        let path = dir.path().join("summary.json");
        let save = out.prepare_report("summary.json").unwrap();
        std::fs::write(&path, b"other run").unwrap();
        let err = save.write_json(&1).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(path).unwrap(), b"other run");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn host_reports_keep_input_indices_if_the_output_directory_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out");
    let out = OutputDir::new(&path);
    std::fs::write(&path, b"not a directory").unwrap();
    let err = Rebuild::new()
        .evtx(EvtxInput::from_path("file.evtx"))
        .carve(CarveInput::from_path("disk.img"))
        .write_logs_to(&out)
        .unwrap_err();
    assert!(err.report.is_incomplete());
    assert_eq!(err.report.inputs.len(), 2);
    assert_eq!(err.report.inputs[0].label, "file.evtx");
    assert_eq!(err.report.inputs[1].label, "disk.img");
    assert_eq!(std::fs::read(path).unwrap(), b"not a directory");
}

#[test]
fn an_output_directory_writes_json_as_it_writes_logs() {
    let dir = tempfile::tempdir().unwrap();
    let out = OutputDir::new(dir.path().join("out"));
    let save = out.prepare_report("notes.json").unwrap();
    assert!(out.path().is_dir());
    assert!(!out.path().join("notes.json").exists());
    let path = save.write_json(&serde_json::json!({"a": 1})).unwrap();
    assert_eq!(path, dir.path().join("out").join("notes.json"));
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(written["a"], 1);
    // Not over a file, unless told to; never out of the directory.
    let err = out.prepare_report("notes.json").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    let out = out.on_existing(OnExisting::Replace);
    let save = out.prepare_report("notes.json").unwrap();
    assert!(out.prepare_report("../escape.json").is_err());
    assert!(
        out.clone()
            .protect([&path])
            .prepare_report("notes.json")
            .is_err()
    );
    save.write_json(&2).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"2\n");
    // JSON object keys cannot be pairs. Keep the old file when serialization fails.
    assert!(
        out.prepare_report("notes.json")
            .unwrap()
            .write_json(&BTreeMap::from([((1, 2), 3)]))
            .is_err()
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"2\n");
    assert!(!dir.path().join("escape.json").exists());
    // No temporary file is left.
    assert_eq!(
        std::fs::read_dir(dir.path().join("out")).unwrap().count(),
        1
    );
}

#[test]
fn a_carve_path_protects_the_source_under_every_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("image.raw");
    let log = sample("new-user-security.evtx");
    std::fs::write(&path, &log).unwrap();
    let output = OutputDir::new(dir.path()).on_existing(OnExisting::Replace);
    let rebuild = || Rebuild::new().carve(CarveInput::from_path(&path));
    let report = rebuild().write_to(&output).unwrap();
    assert_eq!(report.inputs[0].label, path.display().to_string());
    assert_eq!(report.inputs[0].written, 4);

    let alias = dir.path().join(evtx::rebuild::REPORT_FILE_NAME);
    std::fs::remove_file(&alias).unwrap();
    std::fs::hard_link(&path, &alias).unwrap();
    let err = rebuild().write_to(&output).unwrap_err();
    assert!(matches!(err.kind, RebuildErrorKind::Write { path, .. } if path == alias));
    assert!(err.report.inputs.is_empty());
    assert_eq!(std::fs::read(alias).unwrap(), log);
}

#[test]
fn an_input_given_by_its_path_is_never_replaced() {
    // The input is in the output directory under the name of a file that the rebuild writes.
    let dir = tempfile::tempdir().unwrap();
    let log = sample("post-Security.evtx");
    let input = dir.path().join("Security_John-PC.evtx");
    std::fs::write(&input, &log).unwrap();
    for on_existing in [OnExisting::Fail, OnExisting::Replace] {
        let failure = Rebuild::new()
            .evtx(EvtxInput::from_path(&input))
            .write_to(&OutputDir::new(dir.path()).on_existing(on_existing))
            .unwrap_err();
        assert!(
            matches!(&failure.kind, RebuildErrorKind::Write { path, .. } if *path == input),
            "{failure:?}"
        );
        assert_eq!(std::fs::read(&input).unwrap(), log);
        assert_eq!(failure.report.inputs[0].label, input.display().to_string());
        // A report says what happened, and no temporary file is left.
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(!name.ends_with(".partial"), "{name}");
        }
        let _ = std::fs::remove_file(dir.path().join(evtx::rebuild::REPORT_FILE_NAME));
        let _ = std::fs::remove_file(dir.path().join("Security_37L4247F27-25.evtx"));
    }
}

#[test]
fn a_rebuild_writes_the_same_bytes_on_every_run() {
    // Pairs of lone records with one ID and timestamp but different values: two records,
    // which go on two generations. Which goes on which, and so every byte written, is the
    // same on every run, with any number of threads.
    let mut image = noise(1000, 21);
    for id in 1..=40u64 {
        for variant in 0..2u64 {
            let value = (id * 2 + variant).to_le_bytes().to_vec();
            image.extend(crafted_record(
                id,
                &crafted_instance(0x1234, 600, &[], &[(0x0a, value)]),
            ));
            image.extend(noise(50, id * 2 + variant));
        }
    }
    let log = sample("security.evtx");
    let run = |threads: usize| {
        let mut carved = CarvedEvtx::new(Cursor::new(image.clone())).unwrap();
        let rebuilt = Rebuild::new()
            .evtx(EvtxInput::from_reader("log", Cursor::new(log.clone())))
            .carve(CarveInput::new("image", &mut carved))
            .threads(threads)
            .write_to_memory()
            .unwrap();
        let files: Vec<(String, Vec<u8>)> = rebuilt
            .files
            .into_iter()
            .map(|file| (file.file_name, file.bytes))
            .collect();
        (files, serde_json::to_string(&rebuilt.report).unwrap())
    };
    let first = run(1);
    assert!(
        first
            .0
            .iter()
            .any(|(name, _)| name == "unknown-log_gen2.evtx"),
        "{:?}",
        first.0.iter().map(|(name, _)| name).collect::<Vec<_>>()
    );
    for threads in [1, 2, 4, 8, 4, 2] {
        let again = run(threads);
        assert_eq!(again.1, first.1, "{threads} threads");
        assert!(again.0 == first.0, "{threads} threads: the files differ");
    }
}

/// `chunk` with its events CRC32 changed, so that it no longer matches.
fn with_bad_events_crc(chunk: &[u8]) -> Vec<u8> {
    let mut chunk = chunk.to_vec();
    chunk[52] ^= 0xff;
    chunk
}

#[test]
fn checking_crc32s_leaves_out_an_evtx_chunk_whose_crc32_does_not_match() {
    let log = sample("security.evtx");
    let chunks = chunks_of(&log);
    let mut damaged = log[..EVTX_FILE_HEADER_SIZE].to_vec();
    for (n, chunk) in chunks.iter().enumerate() {
        if n == 1 {
            damaged.extend(with_bad_events_crc(chunk));
        } else {
            damaged.extend_from_slice(chunk);
        }
    }
    let all: u64 = chunks
        .iter()
        .map(|chunk| records_in(chunk).len() as u64)
        .sum();
    for (validate, unreadable_chunks, written) in [
        (false, 0, all),
        (true, 1, all - records_in(chunks[1]).len() as u64),
    ] {
        let report = rebuild_evtx(damaged.clone())
            .validate_checksums(validate)
            .write_to_memory()
            .unwrap()
            .report;
        check_balance(&report);
        let input = &report.inputs[0];
        assert_eq!(
            input.unreadable_chunks, unreadable_chunks,
            "{validate}: {input:?}"
        );
        assert_eq!(input.written, written, "{validate}: {input:?}");
        assert_eq!(report.is_incomplete(), validate);
    }
}

/// Reopen the input on different bytes when rebuild writes the records.
fn rebuild_changed(log: &[u8], changed: &[u8]) -> MemoryRebuild {
    let mut opened = 0;
    let rebuilt = Rebuild::new()
        .evtx(EvtxInput::open_with("log", || {
            opened += 1;
            Ok(Cursor::new(if opened == 1 { log } else { changed }))
        }))
        .write_to_memory()
        .unwrap();
    assert!(opened >= 2);
    check_balance(&rebuilt.report);
    rebuilt
}

#[test]
fn a_record_with_the_same_header_but_a_changed_body_is_not_written() {
    let log = log_naming(&[("pc", "Security")]);
    let changed = log_naming(&[("pd", "Security")]);
    let start = EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_HEADER_SIZE;
    assert_eq!(log[start..start + 24], changed[start..start + 24]);
    assert_ne!(log[start + 24..], changed[start + 24..]);
    let rebuilt = rebuild_changed(&log, &changed);
    let input = &rebuilt.report.inputs[0];
    assert_eq!(input.losses.not_rewritten, 1, "{input:?}");
    assert!(rebuilt.files.is_empty());
    assert!(rebuilt.report.is_incomplete());
}

#[test]
fn a_record_that_changed_between_the_two_reads_is_not_written() {
    // The second time the log is opened, the records of its second chunk are zeros: they are
    // not written as empty records, but counted as not rewritten.
    let log = sample("security.evtx");
    let chunks = chunks_of(&log);
    let mut changed = log.clone();
    let second = EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE;
    changed[second + EVTX_CHUNK_HEADER_SIZE..second + EVTX_CHUNK_SIZE].fill(0);
    let rebuilt = rebuild_changed(&log, &changed);
    let report = &rebuilt.report;
    let input = &report.inputs[0];
    assert_eq!(
        input.losses.not_rewritten,
        records_in(chunks[1]).len() as u64,
        "{input:?}"
    );
    assert!(report.is_incomplete());
    let files = parse_files(&rebuilt, encoding_rs::WINDOWS_1252);
    let written: usize = files.values().map(Vec::len).sum();
    assert_eq!(written as u64, input.written);
}

#[test]
fn rebuild_uses_fixed_chunk_offsets_even_when_the_header_claims_a_different_size() {
    let mut log = sample("new-user-security.evtx");
    log.truncate(EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE);
    // A complete but invalid chunk follows the four good records. Counting chunks
    // from the wrong offset can mistake it for unrelated bytes beyond the log.
    log.extend(vec![0x55; EVTX_CHUNK_SIZE]);
    for size in [u16::MAX, 4097, 0] {
        log[40..42].copy_from_slice(&size.to_le_bytes());
        let mut empty = log[..EVTX_FILE_HEADER_SIZE].to_vec();
        empty[42..44].copy_from_slice(&0u16.to_le_bytes());
        let empty = rebuild_evtx(empty).write_to_memory().unwrap().report;
        assert!(empty.inputs[0].error.is_none(), "{empty:?}");

        let report = rebuild_evtx(log.clone()).write_to_memory().unwrap().report;
        let input = &report.inputs[0];
        check_balance(&report);
        assert_eq!(input.written, 4, "{size}: {input:?}");
        assert_eq!(input.unreadable_chunks, 1, "{size}: {input:?}");
        assert!(report.is_incomplete());
        assert!(
            matches!(
                input.kind,
                InputKind::Evtx {
                    damaged_file_header: true,
                    ..
                }
            ),
            "{size}: {input:?}"
        );
    }
}

#[test]
fn rebuild_counts_only_missing_live_data_in_a_partial_last_chunk() {
    let log = sample("new-user-security.evtx");
    let chunk = chunks_of(&log)[0];
    let last = u32_at(chunk, 44) as usize;
    let free = u32_at(chunk, 48) as usize;
    for (end, written, lost) in [
        (EVTX_CHUNK_SIZE - 1, 4, 0),
        (free, 4, 0),
        (last + 16, 3, 1),
        (last, 3, 1),
    ] {
        let log = log[..EVTX_FILE_HEADER_SIZE + end].to_vec();
        let report = rebuild_evtx(log).write_to_memory().unwrap().report;
        let input = &report.inputs[0];
        check_balance(&report);
        assert_eq!(input.written, written, "{end}: {input:?}");
        assert_eq!(input.losses.unreadable, lost, "{end}: {input:?}");
        assert_eq!(input.unreadable_chunks, 0);
        assert_eq!(report.is_incomplete(), lost != 0);
    }
}

#[test]
fn rebuild_reports_a_cut_off_chunk_header_but_not_unrelated_trailing_bytes() {
    let log = sample("new-user-security.evtx");
    let complete = &log[..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE];
    for (tail, unreadable) in [
        (b"unrelated bytes".as_slice(), 0),
        (b"ElfChnk", 0),
        (b"ElfChnkX", 0),
        (&[0; 511], 0),
        (&log[EVTX_FILE_HEADER_SIZE..][..511], 1),
    ] {
        let report = rebuild_evtx([complete, tail].concat())
            .evtx(EvtxInput::from_reader(
                "empty",
                Cursor::new(log[..EVTX_FILE_HEADER_SIZE].to_vec()),
            ))
            .write_to_memory()
            .unwrap()
            .report;
        let input = &report.inputs[0];
        check_balance(&report);
        assert_eq!(input.written, 4);
        assert_eq!(input.unreadable_chunks, unreadable, "{input:?}");
        assert_eq!(report.inputs[1].unreadable_chunks, 0);
        assert!(report.inputs[1].error.is_none());
        assert_eq!(report.is_incomplete(), unreadable != 0);
    }
}

#[test]
fn a_short_file_header_with_no_chunk_is_not_a_clean_empty_log() {
    let log = sample("new-user-security.evtx");
    for len in [128, EVTX_FILE_HEADER_SIZE - 1] {
        let report = rebuild_evtx(log[..len].to_vec())
            .write_to_memory()
            .unwrap()
            .report;
        assert!(report.inputs[0].error.is_some());
        assert!(report.is_incomplete());
    }
}

#[test]
fn an_input_that_is_not_an_evtx_file_is_an_error() {
    for data in [b"some notes\n".to_vec(), Vec::new(), vec![0; 70_000]] {
        let report = rebuild_evtx(data.clone()).write_to_memory().unwrap().report;
        let input = &report.inputs[0];
        assert!(input.error.is_some(), "{} bytes: {input:?}", data.len());
        assert!(report.is_incomplete());
    }
}

#[test]
fn a_report_with_no_counted_losses_still_records_a_fatal_error() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("Security_IE8Win7.evtx");
    std::fs::create_dir(&target).unwrap();
    let failure = rebuild_evtx(sample("new-user-security.evtx"))
        .write_to(&OutputDir::new(dir.path()))
        .unwrap_err();
    assert!(matches!(&failure.kind, RebuildErrorKind::Write { path, .. } if path == &target));
    assert_eq!(failure.report.records_lost(), 0);
    assert!(failure.report.is_incomplete());
    let json: serde_json::Value = serde_json::from_slice(
        &std::fs::read(dir.path().join(evtx::rebuild::REPORT_FILE_NAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&failure.report).unwrap(), json);
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains("Security_IE8Win7.evtx")
    );
    assert_eq!(json["incomplete"], true, "{json}");
}

#[test]
fn a_report_write_failure_keeps_the_completed_logs_and_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join(evtx::rebuild::REPORT_FILE_NAME);
    let failure = Rebuild::new()
        .evtx(EvtxInput::open_with("log", || {
            std::fs::write(&report, b"another report")?;
            Ok(Cursor::new(sample("new-user-security.evtx")))
        }))
        .write_to(&OutputDir::new(dir.path()))
        .unwrap_err();
    assert!(matches!(&failure.kind, RebuildErrorKind::Write { path, .. } if path == &report));
    assert_eq!(std::fs::read(&report).unwrap(), b"another report");
    assert_eq!(failure.report.files().count(), 1);
    assert!(failure.report.is_incomplete());
    let json = serde_json::to_value(&failure.report).unwrap();
    assert_eq!(failure.report.error.as_deref(), json["error"].as_str());
    assert_eq!(json["incomplete"], true);
    assert!(
        json["error"]
            .as_str()
            .unwrap()
            .contains(evtx::rebuild::REPORT_FILE_NAME)
    );
}
