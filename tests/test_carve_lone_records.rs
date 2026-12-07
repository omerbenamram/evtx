//! Records whose chunk header is gone, carved by `CarvedEvtx` as lone records.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

use evtx::carve::{CarveOptions, CarvedEvtx, TemplateOrigin};
use evtx::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE, EvtxParser, ParserSettings};

const CLUSTER: usize = 4096;

fn sample(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/samples/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// Bytes that are not EVTX: a simple generator, so that the images are the same each run.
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

/// Each record's JSON, by record ID, from a parser over `data`.
fn json_by_id<T: std::io::Read + std::io::Seek>(parser: EvtxParser<T>) -> BTreeMap<u64, String> {
    let settings = ParserSettings::new().num_threads(1);
    let mut parser = parser.with_configuration(settings);
    let mut out = BTreeMap::new();
    for record in parser.records_json() {
        let record = record.unwrap();
        assert!(
            out.insert(record.event_record_id, record.data).is_none(),
            "record {} came out twice",
            record.event_record_id
        );
    }
    out
}

fn intact(log: &[u8]) -> BTreeMap<u64, String> {
    json_by_id(EvtxParser::from_buffer(log.to_vec()).unwrap())
}

fn carve(
    image: Vec<u8>,
    options: CarveOptions,
) -> (Vec<evtx::carve::LoneRecord>, BTreeMap<u64, String>) {
    let carved = CarvedEvtx::with_options(Cursor::new(image), options).unwrap();
    let lone = carved.lone_records().to_vec();
    (
        lone,
        json_by_id(EvtxParser::from_read_seek(carved).unwrap()),
    )
}

/// Where each record of chunk `chunk` of `log` starts and ends in the chunk, with its ID.
fn records_of_chunk(log: &[u8], chunk: usize) -> Vec<(usize, usize, u64)> {
    let data = &log[EVTX_FILE_HEADER_SIZE + chunk * EVTX_CHUNK_SIZE..][..EVTX_CHUNK_SIZE];
    let free = u32::from_le_bytes(data[48..52].try_into().unwrap()) as usize;
    let mut at = 512;
    let mut out = Vec::new();
    while at < free && data[at..].starts_with(b"\x2a\x2a\0\0") {
        let size = u32::from_le_bytes(data[at + 4..at + 8].try_into().unwrap()) as usize;
        let id = u64::from_le_bytes(data[at + 8..at + 16].try_into().unwrap());
        out.push((at, at + size, id));
        at += size;
    }
    out
}

fn chunk_of(log: &[u8], chunk: usize) -> &[u8] {
    &log[EVTX_FILE_HEADER_SIZE + chunk * EVTX_CHUNK_SIZE..][..EVTX_CHUNK_SIZE]
}

/// The security log with damage: chunks 3 and 7 lose their first cluster (the chunk header and
/// the first records), and chunk 12 is cut into clusters that lie apart, its first lost. The
/// other chunks are intact. Gives the image and the IDs of the records that are whole in it
/// outside any intact chunk.
fn damaged_security_log() -> (Vec<u8>, Vec<u8>, BTreeSet<u64>) {
    let log = sample("security.evtx");
    let chunks = (log.len() - EVTX_FILE_HEADER_SIZE) / EVTX_CHUNK_SIZE;
    let mut image = noise(3000, 1);
    let mut lone = BTreeSet::new();
    let mut scattered = Vec::new();
    for chunk in 0..chunks {
        let data = chunk_of(&log, chunk);
        match chunk {
            3 | 7 => {
                image.extend(noise(CLUSTER, chunk as u64));
                image.extend_from_slice(&data[CLUSTER..]);
                lone.extend(
                    records_of_chunk(&log, chunk)
                        .into_iter()
                        .filter(|&(start, _, _)| start >= CLUSTER)
                        .map(|(_, _, id)| id),
                );
            }
            12 => {
                for cluster in (1..EVTX_CHUNK_SIZE / CLUSTER).rev() {
                    scattered.push(data[cluster * CLUSTER..][..CLUSTER].to_vec());
                }
                lone.extend(
                    records_of_chunk(&log, chunk)
                        .into_iter()
                        .filter(|&(start, end, _)| {
                            start >= CLUSTER && start / CLUSTER == (end - 1) / CLUSTER
                        })
                        .map(|(_, _, id)| id),
                );
            }
            _ => image.extend_from_slice(data),
        }
    }
    for (i, cluster) in scattered.into_iter().enumerate() {
        image.extend(noise(CLUSTER * (1 + i % 3), 100 + i as u64));
        image.extend(cluster);
    }
    image.extend(noise(5000, 2));
    (log, image, lone)
}

#[test]
fn lone_records_render_as_in_the_intact_log() {
    let (log, image, expected_lone) = damaged_security_log();
    let intact = intact(&log);
    let (lone, carved) = carve(image, CarveOptions::new());

    let lone_ids: BTreeSet<u64> = lone.iter().map(|record| record.event_record_id).collect();
    assert_eq!(lone_ids, expected_lone);
    assert_eq!(lone.len(), expected_lone.len(), "no lone record twice");
    for record in &lone {
        assert!(record.chunk.is_some());
        assert_ne!(record.template, TemplateOrigin::MadeUp, "{record:?}");
        assert_eq!(
            carved[&record.event_record_id], intact[&record.event_record_id],
            "{record:?}"
        );
    }
    // Every record of an intact chunk, as before, and the lone ones.
    for (id, json) in &carved {
        assert_eq!(Some(json), intact.get(id), "record {id}");
    }
}

#[test]
fn lone_records_can_be_left_out() {
    let (_, image, _) = damaged_security_log();
    let (lone, carved) = carve(image.clone(), CarveOptions::new().lone_records(false));
    assert!(lone.is_empty());
    let (_, with_lone) = carve(image, CarveOptions::new());
    assert!(carved.len() < with_lone.len());
    for (id, json) in &carved {
        assert_eq!(Some(json), with_lone.get(id));
    }
}

/// Chunk `chunk` of `log` without its first `lost` bytes, in noise: no chunk is carved. Gives
/// the image and the IDs of the records that are whole in it.
fn headless_chunk(log: &[u8], chunk: usize, lost: usize) -> (Vec<u8>, BTreeSet<u64>) {
    let mut image = noise(10_000, 7);
    image.extend(noise(lost, 9));
    image.extend_from_slice(&chunk_of(log, chunk)[lost..]);
    image.extend(noise(10_000, 8));
    let ids = records_of_chunk(log, chunk)
        .into_iter()
        .filter(|&(start, _, _)| start >= lost)
        .map(|(_, _, id)| id)
        .collect();
    (image, ids)
}

#[test]
fn a_lost_chunk_lends_its_templates_to_its_records() {
    for (name, chunk) in [("security.evtx", 1), ("Application.evtx", 2)] {
        let log = sample(name);
        let intact = intact(&log);
        // Its header sector is overwritten: the names and templates of its records are not.
        let (image, expected) = headless_chunk(&log, chunk, 512);
        let (lone, carved) = carve(image, CarveOptions::new());
        let ids: BTreeSet<u64> = lone.iter().map(|r| r.event_record_id).collect();
        assert_eq!(ids, expected, "{name}");
        let mut origins = BTreeMap::new();
        for record in &lone {
            let kind = match record.template {
                TemplateOrigin::Inline => "inline",
                TemplateOrigin::LostChunk { .. } => "lost chunk",
                TemplateOrigin::LoneRecord { .. } => "lone record",
                TemplateOrigin::MadeUp => "made up",
                _ => "other",
            };
            *origins.entry(kind).or_insert(0) += 1;
            let json = &carved[&record.event_record_id];
            let made_up = record.template == TemplateOrigin::MadeUp
                || record.nested_templates.contains(&TemplateOrigin::MadeUp);
            if made_up {
                assert!(json.contains("UnknownTemplate"), "{json}");
            } else {
                assert_eq!(json, &intact[&record.event_record_id], "{name} {record:?}");
            }
        }
        eprintln!("{name}: {origins:?}");
        assert_eq!(origins.len(), 2, "{name}: {origins:?}");
        assert!(
            origins["lost chunk"] > 0 && origins["inline"] > 0,
            "{origins:?}"
        );
    }
}

#[test]
fn a_record_whose_template_is_lost_still_comes_out() {
    let log = sample("security.evtx");
    // Its first cluster held the chunk's names: the templates that the rest define use them.
    let (image, expected) = headless_chunk(&log, 3, CLUSTER);
    let intact: BTreeMap<u64, (String, evtx::Timestamp)> = {
        let mut parser = EvtxParser::from_buffer(log.clone()).unwrap();
        parser
            .records()
            .map(|record| {
                let record = record.unwrap();
                (record.event_record_id, (record.data, record.timestamp))
            })
            .collect()
    };
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let lone = carved.lone_records().to_vec();
    assert_eq!(lone.len(), expected.len());
    let mut parser = EvtxParser::from_read_seek(carved).unwrap();
    let mut seen = BTreeSet::new();
    for record in parser.records() {
        let record = record.unwrap();
        assert!(seen.insert(record.event_record_id));
        let (_, timestamp) = &intact[&record.event_record_id];
        assert_eq!(&record.timestamp, timestamp);
        let xml = roxmltree::Document::parse(&record.data).unwrap();
        let root = xml.root_element();
        assert_eq!(root.tag_name().name(), "Event");
        let unknown = root.first_element_child().unwrap();
        assert_eq!(unknown.tag_name().name(), "UnknownTemplate");
        assert!(unknown.attribute("TemplateId").unwrap().starts_with("0x"));
        for (i, value) in unknown.children().filter(|n| n.is_element()).enumerate() {
            assert_eq!(value.tag_name().name(), format!("Value{i}"));
            assert!(value.attribute("Type").is_some());
        }
    }
    assert_eq!(seen, expected);
    for record in &lone {
        assert_eq!(record.template, TemplateOrigin::MadeUp);
        assert_eq!(record.timestamp, intact[&record.event_record_id].1);
    }
}

#[cfg(feature = "wevt_templates")]
#[test]
fn a_wevt_cache_gives_lost_templates() {
    use evtx::wevt_templates::{WevtCache, extract_wevt_template_resources};

    let mut cache = WevtCache::new();
    for dll in [
        "adtschema.dll",
        "lsasrv.dll",
        "scesrv.dll",
        "services.exe",
        "wevtsvc.dll",
    ] {
        let dll = sample(&format!("dlls/{dll}"));
        for resource in extract_wevt_template_resources(&dll).unwrap() {
            cache.add_wevt_blob(resource.data).unwrap();
        }
    }
    let log = sample("2-system-Security-dirty.evtx");
    let intact = intact(&log);
    let (image, expected) = headless_chunk(&log, 1, CLUSTER);
    let options = CarveOptions::new().wevt_cache(Some(std::sync::Arc::new(cache)));
    let (lone, carved) = carve(image, options);
    assert_eq!(lone.len(), expected.len());
    let mut from_cache = 0;
    for record in &lone {
        if !matches!(
            record.nested_templates[..],
            [TemplateOrigin::WevtCache { .. }]
        ) {
            continue;
        }
        from_cache += 1;
        // Its outer template (the System part) is lost: its event data comes out in a value.
        let carved: serde_json::Value =
            serde_json::from_str(&carved[&record.event_record_id]).unwrap();
        let intact: serde_json::Value =
            serde_json::from_str(&intact[&record.event_record_id]).unwrap();
        let values = carved["Event"]["UnknownTemplate"].as_object().unwrap();
        let mut binxml = values
            .values()
            .find(|value| value["#attributes"]["Type"] == "BinXml")
            .unwrap()
            .clone();
        binxml.as_object_mut().unwrap().remove("#attributes");
        let event = &intact["Event"];
        let expected = match event.get("EventData") {
            Some(event_data) => serde_json::json!({ "EventData": event_data }),
            None => event["UserData"].clone(),
        };
        assert_eq!(binxml, expected);
    }
    assert!(from_cache > 50, "{from_cache}");
}

/// A FILETIME in 2020.
const FILETIME: u64 = 132_223_104_000_000_000;

/// A record with `body` as its BinXML.
fn crafted_record(id: u64, body: &[u8]) -> Vec<u8> {
    let size = (24 + body.len() + 4) as u32;
    let mut record = b"\x2a\x2a\0\0".to_vec();
    record.extend_from_slice(&size.to_le_bytes());
    record.extend_from_slice(&id.to_le_bytes());
    record.extend_from_slice(&FILETIME.to_le_bytes());
    record.extend_from_slice(body);
    record.extend_from_slice(&size.to_le_bytes());
    record
}

/// A template instance stream: fragment header, instance of template `template_id` whose
/// definition is at `def_offset`, `definition` (the bytes after the offset field, before the
/// value count), then the values with their types.
fn crafted_instance(
    template_id: u32,
    def_offset: u32,
    definition: &[u8],
    values: &[(u8, Vec<u8>)],
) -> Vec<u8> {
    let mut body = vec![0x0f, 0x01, 0x01, 0x00, 0x0c, 0x01];
    body.extend_from_slice(&template_id.to_le_bytes());
    body.extend_from_slice(&def_offset.to_le_bytes());
    body.extend_from_slice(definition);
    body.extend_from_slice(&(values.len() as u32).to_le_bytes());
    for (value_type, value) in values {
        body.extend_from_slice(&(value.len() as u16).to_le_bytes());
        body.extend_from_slice(&[*value_type, 0]);
    }
    for (_, value) in values {
        body.extend_from_slice(value);
    }
    body.push(0x00);
    body
}

/// A template definition header with `guid`'s first 4 bytes `template_id`, claiming
/// `data_size` bytes, followed by `data`.
fn crafted_definition(template_id: u32, data_size: u32, data: &[u8]) -> Vec<u8> {
    let mut definition = 0u32.to_le_bytes().to_vec();
    definition.extend_from_slice(&template_id.to_le_bytes());
    definition.extend_from_slice(&[0x11; 12]);
    definition.extend_from_slice(&data_size.to_le_bytes());
    definition.extend_from_slice(data);
    definition
}

fn carve_crafted(records: &[Vec<u8>]) -> (Vec<evtx::carve::LoneRecord>, Vec<String>) {
    let mut image = noise(1000, 3);
    for record in records {
        image.extend_from_slice(record);
        image.extend(noise(100, record.len() as u64));
    }
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let lone = carved.lone_records().to_vec();
    let mut parser = EvtxParser::from_read_seek(carved).unwrap();
    let xml = parser
        .records()
        .map(|record| {
            record
                .map(|record| record.data)
                .unwrap_or_else(|err| err.to_string())
        })
        .collect();
    (lone, xml)
}

#[test]
fn crafted_lone_records_do_not_break_carving() {
    let string =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let mut records = Vec::new();
    // A record that claims more than a chunk holds, and one that claims all of the source.
    let mut huge = crafted_record(1, &crafted_instance(7, 0, &[], &[]));
    huge[4..8].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
    records.push(huge);
    // An inline definition that claims 4 GiB.
    records.push(crafted_record(
        2,
        &crafted_instance(7, 0, &crafted_definition(7, u32::MAX, &[]), &[]),
    ));
    // Inline definitions whose name references point past the source, into noise and at
    // themselves, under a definition offset that puts their chunk before the source's start.
    for (id, name_offset) in [(3u64, u32::MAX), (4, 600), (5, 0)] {
        let mut element = vec![0x01, 0xff, 0xff, 0, 0, 0, 0];
        element.extend_from_slice(&name_offset.to_le_bytes());
        element.extend_from_slice(&[0x02, 0x0d, 0, 0, 0x01, 0x04, 0x00]);
        let definition = crafted_definition(9, element.len() as u32, &element);
        let instance = crafted_instance(9, 0x8000, &definition, &[(0x01, string("text"))]);
        records.push(crafted_record(id, &instance));
    }
    // A definition offset that points anywhere, with no definition.
    records.push(crafted_record(
        6,
        &crafted_instance(0x1234, 0xdead_beef, &[], &[(0x08, vec![1, 0, 0, 0])]),
    ));
    // BinXML values nested 200 deep.
    let mut nested = crafted_instance(0x55, 600, &[], &[]);
    for _ in 0..200 {
        nested = crafted_instance(0x55, 600, &[], &[(0x21, nested)]);
    }
    records.push(crafted_record(7, &nested));
    // So many values that its made-up template doesn't fit in a chunk.
    let many: Vec<(u8, Vec<u8>)> = (0..12_000).map(|_| (0x00, Vec::new())).collect();
    records.push(crafted_record(8, &crafted_instance(0x66, 600, &[], &many)));

    let (lone, xml) = carve_crafted(&records);
    let ids: Vec<u64> = lone.iter().map(|record| record.event_record_id).collect();
    assert_eq!(ids, [3, 4, 5, 6, 7, 8]);
    for record in &lone[..4] {
        assert_eq!(record.template, TemplateOrigin::MadeUp, "{record:?}");
        assert!(record.chunk.is_some());
    }
    assert_eq!(lone[5].chunk, None, "too big for a chunk");
    // The records that fit come out, each with its value.
    assert_eq!(xml.len(), 5, "{xml:?}");
    for (record, text) in xml.iter().take(3).zip(["text", "text", "text"]) {
        assert!(
            record.contains("<UnknownTemplate TemplateId=\"0x00000009\">"),
            "{record}"
        );
        assert!(record.contains(&format!("<Value0 Type=\"UnicodeString\">{text}</Value0>")));
    }
    assert!(
        xml[3].contains("<Value0 Type=\"UInt32\">1</Value0>"),
        "{}",
        xml[3]
    );
}

#[test]
fn many_lone_records_carve_in_linear_time() {
    // 30,000 records of one lost template, back to back.
    let records: Vec<Vec<u8>> = (0..30_000u64)
        .map(|id| {
            crafted_record(
                id + 1,
                &crafted_instance(0x77, 600, &[], &[(0x0a, id.to_le_bytes().to_vec())]),
            )
        })
        .collect();
    let started = std::time::Instant::now();
    let (lone, xml) = carve_crafted(&records);
    assert_eq!(lone.len(), 30_000);
    assert_eq!(xml.len(), 30_000);
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
}

#[test]
fn a_template_table_that_loops_does_not_hang_the_search() {
    let log = sample("security.evtx");
    let mut chunk = chunk_of(&log, 0).to_vec();
    // Each template table entry links to itself.
    for bucket in 0..32 {
        let at = 384 + bucket * 4;
        let offset = u32::from_le_bytes(chunk[at..at + 4].try_into().unwrap()) as usize;
        if offset != 0 {
            let link = (offset as u32).to_le_bytes();
            chunk[offset..offset + 4].copy_from_slice(&link);
        }
    }
    let mut image = chunk;
    image.extend(noise(300, 4));
    image.extend(crafted_record(
        5,
        &crafted_instance(0x1234, 600, &[], &[(0x08, vec![1, 0, 0, 0])]),
    ));
    image.extend(noise(300, 5));
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    assert_eq!(carved.chunk_offsets(), [0]);
    assert_eq!(carved.lone_records().len(), 1);
    assert_eq!(carved.lone_records()[0].template, TemplateOrigin::MadeUp);
}

#[test]
fn an_intact_log_has_no_lone_records() {
    let log = sample("security.evtx");
    let mut image = noise(5000, 11);
    image.extend_from_slice(&log[EVTX_FILE_HEADER_SIZE..]);
    image.extend(noise(5000, 12));
    for recover in [false, true] {
        let carved = CarvedEvtx::new(Cursor::new(image.clone())).unwrap();
        assert!(carved.lone_records().is_empty());
        assert_eq!(carved.chunk_offsets().len(), 26);
        let settings = ParserSettings::new().recover_records(recover);
        let mut parser = EvtxParser::from_read_seek(carved)
            .unwrap()
            .with_configuration(settings);
        assert_eq!(parser.records().count(), 2261);
    }
}

#[test]
fn a_headless_copy_of_a_carved_chunk_adds_nothing() {
    // A stale copy of part of a chunk (an old cluster of the log, say), next to the log.
    let log = sample("security.evtx");
    let mut image = log[EVTX_FILE_HEADER_SIZE..].to_vec();
    image.extend(noise(3000, 13));
    image.extend_from_slice(&chunk_of(&log, 5)[CLUSTER..]);
    let (lone, carved) = carve(image, CarveOptions::new());
    assert!(lone.is_empty(), "{lone:?}");
    assert_eq!(carved, intact(&log));
}
