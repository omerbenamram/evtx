//! Records whose chunk header is gone, carved by `CarvedEvtx` as lone records.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use evtx::carve::{
    CarveOptions, CarvedEvtx, DefinitionSite, LoneRecordLosses, LoneTemplate, Scan, TemplateOrigin,
};
use evtx::{EvtxParser, ParserSettings};

mod fixtures;
use fixtures::{
    BadSectors, CLUSTER, EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE, EVTX_RECORD_MAGIC, chunk_of,
    crafted_definition, crafted_instance, crafted_record, noise, records_in, sample,
};

/// Each record's JSON, by record ID, from a parser over `data`. Unlike
/// `fixtures::json_by_id`, every record must parse.
fn all_json_by_id<T: std::io::Read + std::io::Seek>(
    parser: EvtxParser<T>,
) -> BTreeMap<u64, String> {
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
    all_json_by_id(EvtxParser::from_buffer(log.to_vec()).unwrap())
}

fn carve(
    image: Vec<u8>,
    options: CarveOptions,
) -> (Vec<evtx::carve::LoneRecord>, BTreeMap<u64, String>) {
    let carved = CarvedEvtx::with_options(Cursor::new(image), options).unwrap();
    let lone = carved.lone_records().to_vec();
    (
        lone,
        all_json_by_id(EvtxParser::from_read_seek(carved).unwrap()),
    )
}

/// Where each record of chunk `chunk` of `log` starts and ends in the chunk, with its ID.
fn records_of_chunk(log: &[u8], chunk: usize) -> Vec<(usize, usize, u64)> {
    let data = chunk_of(log, chunk);
    records_in(data)
        .into_iter()
        .map(|record| {
            let id = u64::from_le_bytes(data[record.start + 8..][..8].try_into().unwrap());
            (record.start, record.end, id)
        })
        .collect()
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
        assert!(!record.template.is_synthetic(), "{record:?}");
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
    let (lone, carved) = carve(image.clone(), CarveOptions::new().scan(Scan::ChunksOnly));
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
                LoneTemplate::Defined(DefinitionSite::InRecord) => "inline",
                LoneTemplate::Defined(DefinitionSite::LostChunk { .. }) => "lost chunk",
                LoneTemplate::Matched {
                    origin: TemplateOrigin::LoneRecord { .. },
                    ..
                } => "lone record",
                LoneTemplate::Synthetic => "synthetic",
                _ => "other",
            };
            *origins.entry(kind).or_insert(0) += 1;
            let json = &carved[&record.event_record_id];
            if record.has_synthetic_template() {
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
        assert_eq!(record.template, LoneTemplate::Synthetic);
        assert_eq!(record.timestamp, intact[&record.event_record_id].1);
    }
}

#[cfg(feature = "wevt_templates")]
#[test]
fn a_wevt_cache_gives_lost_templates() {
    use evtx::wevt_templates::{WevtCache, extract_wevt_template_resources};

    let mut cache = WevtCache::new();
    for dll in PROVIDER_BINARIES {
        let dll = sample(&format!("dlls/{dll}"));
        for resource in extract_wevt_template_resources(&dll).unwrap() {
            cache.add_wevt_blob(resource.data).unwrap();
        }
    }
    let log = sample("2-system-Security-dirty.evtx");
    let intact = intact(&log);
    let (image, expected) = headless_chunk(&log, 1, CLUSTER);
    let options = CarveOptions::new().wevt_cache(std::sync::Arc::new(cache));
    let (lone, carved) = carve(image, options);
    assert_eq!(lone.len(), expected.len());
    let mut from_cache = 0;
    for record in &lone {
        let [nested] = &record.nested_templates[..] else {
            continue;
        };
        if !matches!(
            nested,
            LoneTemplate::Matched {
                origin: TemplateOrigin::WevtCache { .. },
                ..
            }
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

/// The lone records carved from `records` among noise, what the parser gives of them, and the
/// records that the carve left out.
fn carve_crafted(
    records: &[Vec<u8>],
) -> (Vec<evtx::carve::LoneRecord>, Vec<String>, LoneRecordLosses) {
    let mut image = noise(1000, 3);
    for record in records {
        image.extend_from_slice(record);
        image.extend(noise(100, record.len() as u64));
    }
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let lone = carved.lone_records().to_vec();
    let mut parser = EvtxParser::from_read_seek(&mut carved).unwrap();
    let xml = parser
        .records()
        .map(|record| {
            record
                .map(|record| record.data)
                .unwrap_or_else(|err| err.to_string())
        })
        .collect();
    drop(parser);
    (lone, xml, carved.lone_record_losses())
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
    // BinXML values nested 200 deep: deeper than a value is read, so it can't be written into
    // a chunk to render as it did, and is left out.
    let mut nested = crafted_instance(0x55, 600, &[], &[]);
    for _ in 0..200 {
        nested = crafted_instance(0x55, 600, &[], &[(0x21, nested)]);
    }
    records.push(crafted_record(7, &nested));
    // So many values that its made-up template doesn't fit in a chunk.
    let many: Vec<(u8, Vec<u8>)> = (0..12_000).map(|_| (0x00, Vec::new())).collect();
    records.push(crafted_record(8, &crafted_instance(0x66, 600, &[], &many)));

    let (lone, xml, left_out) = carve_crafted(&records);
    let ids: Vec<u64> = lone.iter().map(|record| record.event_record_id).collect();
    assert_eq!(ids, [3, 4, 5, 6, 8]);
    // The record nested too deep to write, and the one too large for a chunk.
    assert_eq!(left_out.unparsable, 1, "{left_out:?}");
    assert_eq!(left_out.too_large, 1, "{left_out:?}");
    assert_eq!(left_out.total(), 2, "{left_out:?}");
    for record in &lone[..4] {
        assert_eq!(record.template, LoneTemplate::Synthetic, "{record:?}");
        assert!(record.chunk.is_some());
    }
    assert_eq!(lone[4].chunk, None, "too big for a chunk");
    // The records that fit come out, each with its value.
    assert_eq!(xml.len(), 4, "{xml:?}");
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
    let (lone, xml, _) = carve_crafted(&records);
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
    assert_eq!(carved.lone_records()[0].template, LoneTemplate::Synthetic);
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

/// A template definition with GUID `guid` whose body is `<Data>%1</Data>`, for an instance
/// whose `def_offset` puts it there in its chunk: its name follows its reference, as the first
/// use of a name in a chunk does.
fn crafted_data_definition(guid: [u8; 16], def_offset: u32) -> Vec<u8> {
    let name: Vec<u16> = "Data".encode_utf16().collect();
    let hash = name.iter().fold(0u32, |hash, &unit| {
        hash.wrapping_mul(65599).wrapping_add(u32::from(unit))
    }) as u16;
    // Next, GUID and data size: 24 bytes; the element token, dependency and size: 7 more.
    let name_offset = def_offset + 24 + 7 + 4;
    let mut element = name_offset.to_le_bytes().to_vec();
    element.extend_from_slice(&0u32.to_le_bytes());
    element.extend_from_slice(&hash.to_le_bytes());
    element.extend_from_slice(&(name.len() as u16).to_le_bytes());
    element.extend(name.iter().flat_map(|unit| unit.to_le_bytes()));
    element.extend_from_slice(&[0, 0]);
    // Close the start tag, the substitution of value 0 as a string, end the element.
    element.extend_from_slice(&[0x02, 0x0d, 0x00, 0x00, 0x01, 0x04]);
    let mut data = vec![0x01, 0xff, 0xff];
    data.extend_from_slice(&(element.len() as u32).to_le_bytes());
    data.extend(element);
    data.push(0x00);
    let mut definition = 0u32.to_le_bytes().to_vec();
    definition.extend_from_slice(&guid);
    definition.extend_from_slice(&(data.len() as u32).to_le_bytes());
    definition.extend(data);
    definition
}

#[test]
fn many_lone_definitions_and_guids_of_one_template_id_carve_in_linear_time() {
    // Pairs of records: one defines its template, a GUID of its own that starts with the same
    // template ID as all the others, and the next uses it. Each pair is in a lost chunk of its
    // own, which the definition says where it starts.
    const PAIRS: u64 = 40_000;
    const DEF_OFFSET: u32 = 600;
    let string =
        |text: &str| -> Vec<u8> { text.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let mut image = noise(2000, 21);
    for pair in 0..PAIRS {
        let mut guid = [0x22; 16];
        guid[..4].copy_from_slice(&0x99u32.to_le_bytes());
        guid[4..12].copy_from_slice(&pair.to_le_bytes());
        let value = string(&format!("defined {pair}"));
        let definer = crafted_record(
            2 * pair + 1,
            &crafted_instance(
                0x99,
                DEF_OFFSET,
                &crafted_data_definition(guid, DEF_OFFSET),
                &[(0x01, value)],
            ),
        );
        let value = string(&format!("used {pair}"));
        let user = crafted_record(
            2 * pair + 2,
            &crafted_instance(0x99, DEF_OFFSET, &[], &[(0x01, value)]),
        );
        // The definition starts 24 + 6 + 4 + 4 bytes into the definer.
        assert!(image.len() + 38 >= DEF_OFFSET as usize);
        image.extend(definer);
        image.extend(user);
    }
    let started = std::time::Instant::now();
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let lone = carved.lone_records().to_vec();
    let elapsed = started.elapsed();
    assert_eq!(lone.len() as u64, 2 * PAIRS);
    for pair in lone.chunks(2) {
        assert_eq!(
            pair[0].template,
            LoneTemplate::Defined(DefinitionSite::InRecord),
            "{pair:?}"
        );
        assert!(
            matches!(
                pair[1].template,
                LoneTemplate::Defined(DefinitionSite::LostChunk { .. })
            ),
            "{pair:?}"
        );
    }
    let records = all_json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    assert_eq!(records.len() as u64, 2 * PAIRS);
    assert!(
        records[&2].contains("\"Data\":\"used 0\""),
        "{}",
        records[&2]
    );
    assert!(
        records[&(2 * PAIRS)].contains(&format!("\"Data\":\"used {}\"", PAIRS - 1)),
        "{}",
        records[&(2 * PAIRS)]
    );
    eprintln!("carved in {elapsed:?}");
    assert!(elapsed < std::time::Duration::from_secs(20), "{elapsed:?}");
}

#[test]
fn a_bad_sector_after_a_lone_record_does_not_lose_it() {
    let mut image = noise(5000, 31);
    let record = crafted_record(
        42,
        &crafted_instance(0x1234, 600, &[], &[(0x08, vec![7, 0, 0, 0])]),
    );
    let after = image.len() + record.len();
    image.extend(record);
    image.extend(noise(20_000, 32));
    // A bad page 8 KiB after the record: not in it, but within 64 KiB of it.
    let bad_page = ((after as u64 + 8192) / 4096) * 4096;
    let source = BadSectors {
        inner: Cursor::new(image),
        bad: bad_page..bad_page + 512,
    };
    let carved = CarvedEvtx::new(source).unwrap();
    assert_eq!(carved.unreadable_bytes(), 4096);
    let ids: Vec<u64> = carved
        .lone_records()
        .iter()
        .map(|record| record.event_record_id)
        .collect();
    assert_eq!(ids, [42]);
}

#[test]
fn records_past_a_bad_sector_in_a_carved_chunk_are_lone_records() {
    let log = sample("security.evtx");
    let mut image = noise(4096, 33);
    let start = image.len();
    image.extend_from_slice(&log[EVTX_FILE_HEADER_SIZE..]);
    // A bad page in the middle of chunk 2: the chunk is carved up to it, and the records after
    // it are read on their own, with the chunk's templates.
    let chunk = 2;
    let bad = (start + chunk * EVTX_CHUNK_SIZE + 8 * CLUSTER) as u64;
    let lost: BTreeSet<u64> = records_of_chunk(&log, chunk)
        .into_iter()
        .filter(|&(from, to, _)| from < 9 * CLUSTER && to > 8 * CLUSTER)
        .map(|(_, _, id)| id)
        .collect();
    let after: BTreeSet<u64> = records_of_chunk(&log, chunk)
        .into_iter()
        .filter(|&(from, _, _)| from >= 9 * CLUSTER)
        .map(|(_, _, id)| id)
        .collect();
    assert!(!lost.is_empty() && after.len() > 20, "{lost:?} {after:?}");
    let source = BadSectors {
        inner: Cursor::new(image),
        bad: bad..bad + 512,
    };
    let carved = CarvedEvtx::new(source).unwrap();
    let lone: BTreeSet<u64> = carved
        .lone_records()
        .iter()
        .map(|record| record.event_record_id)
        .collect();
    assert_eq!(lone, after);
    let chunk_offset = (start + chunk * EVTX_CHUNK_SIZE) as u64;
    for record in carved.lone_records() {
        let origins = std::iter::once(&record.template).chain(&record.nested_templates);
        for origin in origins {
            assert!(
                matches!(
                    origin,
                    LoneTemplate::Defined(DefinitionSite::InRecord)
                        | LoneTemplate::Defined(DefinitionSite::CarvedChunk { .. })
                        | LoneTemplate::Matched {
                            origin: TemplateOrigin::CarvedChunk { .. },
                            ..
                        }
                ),
                "{record:?}"
            );
            if let LoneTemplate::Defined(DefinitionSite::CarvedChunk { offset: at })
            | LoneTemplate::Matched {
                origin: TemplateOrigin::CarvedChunk { offset: at },
                ..
            } = origin
            {
                assert_eq!(*at, chunk_offset, "{record:?}");
            }
        }
    }
    assert!(carved.lone_records().iter().any(|record| {
        record.template
            == LoneTemplate::Defined(DefinitionSite::CarvedChunk {
                offset: chunk_offset,
            })
    }));
    let carved = all_json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    let mut expected = intact(&log);
    expected.retain(|id, _| !lost.contains(id));
    assert_eq!(carved, expected);
}

#[test]
fn a_bad_record_in_a_lone_records_chunk_costs_only_itself() {
    use std::io::Read;
    let mut image = noise(1000, 41);
    for id in 1..=30u64 {
        image.extend(crafted_record(
            id,
            &crafted_instance(0x1234, 600, &[], &[(0x0a, id.to_le_bytes().to_vec())]),
        ));
        image.extend(noise(50, id));
    }
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    assert_eq!(carved.lone_records().len(), 30);
    assert!(
        carved
            .lone_records()
            .iter()
            .all(|record| record.chunk == Some(0))
    );
    let mut file = Vec::new();
    carved.read_to_end(&mut file).unwrap();
    // The magic of the chunk's third record.
    let chunk = &mut file[EVTX_FILE_HEADER_SIZE..][..EVTX_CHUNK_SIZE];
    let third = memchr::memmem::find_iter(chunk, EVTX_RECORD_MAGIC)
        .nth(2)
        .unwrap();
    chunk[third] = 0x2b;
    let mut parser = EvtxParser::from_buffer(file).unwrap();
    let mut ids = Vec::new();
    let mut errors = 0;
    for record in parser.records() {
        match record {
            Ok(record) => ids.push(record.event_record_id),
            Err(_) => errors += 1,
        }
    }
    assert_eq!(errors, 1);
    let expected: Vec<u64> = (1..=30).filter(|&id| id != 3).collect();
    assert_eq!(ids, expected);
}

#[test]
fn the_chunks_of_lone_records_read_the_same_each_time() {
    use std::io::{Read, Seek, SeekFrom};
    let (_, image, _) = damaged_security_log();
    let mut carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let lone_chunks: BTreeSet<u64> = carved
        .lone_records()
        .iter()
        .filter_map(|record| record.chunk)
        .collect();
    assert!(lone_chunks.len() > 1, "{lone_chunks:?}");
    let mut first = Vec::new();
    carved.read_to_end(&mut first).unwrap();
    // Read again, the chunks in another order, so that each is written again.
    let mut second = vec![0u8; first.len()];
    for &chunk in lone_chunks.iter().rev() {
        let at = EVTX_FILE_HEADER_SIZE + chunk as usize * EVTX_CHUNK_SIZE;
        carved.seek(SeekFrom::Start(at as u64)).unwrap();
        carved
            .read_exact(&mut second[at..at + EVTX_CHUNK_SIZE])
            .unwrap();
    }
    carved.seek(SeekFrom::Start(0)).unwrap();
    let first_lone =
        EVTX_FILE_HEADER_SIZE + *lone_chunks.first().unwrap() as usize * EVTX_CHUNK_SIZE;
    carved.read_exact(&mut second[..first_lone]).unwrap();
    assert!(first == second);
}

/// A source whose bytes the test can change after carving.
/// A clone shares the bytes, the bad range and the count of reads.
#[derive(Clone)]
struct Shared {
    data: Arc<Mutex<Vec<u8>>>,
    /// The bytes that can't be read, from when the test says.
    bad: Arc<Mutex<std::ops::Range<u64>>>,
    /// How many reads there were.
    reads: Arc<AtomicUsize>,
    /// A byte to change, and after how many more reads that cover it.
    flip: Arc<Mutex<Option<(usize, u32)>>>,
    pos: u64,
}

impl Shared {
    fn new(data: Vec<u8>) -> Self {
        Shared {
            data: Arc::new(Mutex::new(data)),
            bad: Default::default(),
            reads: Default::default(),
            flip: Default::default(),
            pos: 0,
        }
    }
}

impl std::io::Read for Shared {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        let bad = self.bad.lock().unwrap().clone();
        if self.pos < bad.end && bad.start < self.pos + buf.len() as u64 {
            return Err(std::io::Error::other("bad sector"));
        }
        let mut data = self.data.lock().unwrap();
        let mut flip = self.flip.lock().unwrap();
        if let Some((byte, after)) = *flip
            && (self.pos as usize..self.pos as usize + buf.len()).contains(&byte)
        {
            if after == 0 {
                data[byte] ^= 0xff;
                *flip = None;
            } else {
                *flip = Some((byte, after - 1));
            }
        }
        let at = (self.pos as usize).min(data.len());
        let n = buf.len().min(data.len() - at);
        buf[..n].copy_from_slice(&data[at..at + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for Shared {
    fn seek(&mut self, pos: std::io::SeekFrom) -> std::io::Result<u64> {
        let len = self.data.lock().unwrap().len() as i64;
        self.pos = match pos {
            std::io::SeekFrom::Start(at) => at as i64,
            std::io::SeekFrom::End(delta) => len + delta,
            std::io::SeekFrom::Current(delta) => self.pos as i64 + delta,
        } as u64;
        Ok(self.pos)
    }
}

/// Carves ten lone records, changes record `changed + 1` in the source before its chunk is
/// read, and checks that only it is left out.
fn change_a_lone_record_after_carving(changed: usize) {
    use std::io::{Read, Seek, SeekFrom};
    let (image, ends) = ten_lone_records();
    let source = Shared::new(image);
    let data = source.data.clone();
    let mut carved = CarvedEvtx::new(source).unwrap();
    assert_eq!(carved.lone_records().len(), 10);
    let chunk = EVTX_FILE_HEADER_SIZE as u64;
    let mut header = [0u8; 512];
    carved.seek(SeekFrom::Start(chunk)).unwrap();
    carved.read_exact(&mut header).unwrap();
    assert_eq!(carved.lone_record_losses().total(), 0);
    // The record's value changes in the source before its chunk is read: its last byte is
    // before the end of the stream and the copy of the record's size.
    data.lock().unwrap()[ends[changed] - 4 - 1 - 1] ^= 0xff;
    // The chunk is laid out as planned, and its header is the one read before.
    let mut written = vec![0u8; EVTX_CHUNK_SIZE];
    carved.seek(SeekFrom::Start(chunk)).unwrap();
    carved.read_exact(&mut written).unwrap();
    assert!(written[..512] == header[..]);
    assert_eq!(carved.lone_record_losses().total(), 1);
    carved.seek(SeekFrom::Start(0)).unwrap();
    let mut parser = EvtxParser::from_read_seek(&mut carved).unwrap();
    let mut ids = Vec::new();
    let mut errors = 0;
    for record in parser.records() {
        match record {
            Ok(record) => ids.push(record.event_record_id),
            Err(_) => errors += 1,
        }
    }
    drop(parser);
    let expected: Vec<u64> = (1..=10).filter(|&id| id != changed as u64 + 1).collect();
    assert_eq!(ids, expected);
    assert_eq!(errors, 1);
    // Counted once, though its chunk was written twice.
    assert_eq!(carved.lone_record_losses().total(), 1);
}

#[test]
fn a_lone_record_that_changes_after_carving_is_left_out() {
    change_a_lone_record_after_carving(3);
}

#[test]
fn a_lone_record_whose_template_others_use_can_be_left_out() {
    // The first record holds the template's definition and its names, which the others use.
    change_a_lone_record_after_carving(0);
}

#[test]
fn printing_a_carve_counts_a_lone_record_left_out_once() {
    // `evtx_dump --carve` prints the chunks that `try_for_each_rendered_chunk` gives, and adds
    // the lone records left out. A record left out of its chunk is no parser error there as
    // well. The chunk's CRC32s are the carve's, so checking them does not leave the others out.
    for validate in [false, true] {
        let (image, ends) = ten_lone_records();
        let source = Shared::new(image);
        let data = source.data.clone();
        let mut carved = CarvedEvtx::new(source).unwrap();
        data.lock().unwrap()[ends[3] - 4 - 1 - 1] ^= 0xff;
        let settings = ParserSettings::new()
            .num_threads(1)
            .validate_checksums(validate);
        let options = evtx::RenderOptions {
            format: evtx::RenderFormat::Json,
            record_numbers: false,
        };
        let (mut ids, mut errors) = (Vec::new(), 0);
        let Ok(()) = carved
            .try_for_each_rendered_chunk(settings, options, |chunk| {
                for item in &chunk.items {
                    match item {
                        evtx::RenderedChunkItem::Record {
                            event_record_id, ..
                        } => ids.push(*event_record_id),
                        evtx::RenderedChunkItem::Failed(_) => errors += 1,
                    }
                }
                Ok::<_, std::convert::Infallible>(())
            })
            .unwrap();
        let expected: Vec<u64> = (1..=10).filter(|&id| id != 4).collect();
        assert_eq!(ids, expected, "validate {validate}");
        assert_eq!(errors, 0);
        assert_eq!(carved.lone_record_losses().total(), 1);
    }
}

/// Ten lone records with 50 bytes of noise after each, and where each ends.
fn ten_lone_records() -> (Vec<u8>, Vec<usize>) {
    let mut image = noise(1000, 51);
    let mut ends = Vec::new();
    for id in 1..=10u64 {
        image.extend(crafted_record(
            id,
            &crafted_instance(0x1234, 600, &[], &[(0x0a, id.to_le_bytes().to_vec())]),
        ));
        ends.push(image.len());
        image.extend(noise(50, id));
    }
    (image, ends)
}

#[test]
fn a_lone_record_that_cannot_be_read_again_is_counted() {
    let (image, ends) = ten_lone_records();
    let source = Shared::new(image);
    let handle = source.clone();
    let mut carved = CarvedEvtx::new(source).unwrap();
    assert_eq!(carved.lone_records().len(), 10);
    // Record 6 can't be read once it has been found.
    *handle.bad.lock().unwrap() = ends[5] as u64 - 10..ends[5] as u64 - 9;
    let mut parser = EvtxParser::from_read_seek(&mut carved).unwrap();
    let ids: Vec<u64> = parser
        .records()
        .filter_map(|record| record.ok())
        .map(|record| record.event_record_id)
        .collect();
    drop(parser);
    assert_eq!(ids, [1, 2, 3, 4, 5, 7, 8, 9, 10]);
    assert_eq!(carved.lone_record_losses().total(), 1);
}

#[test]
fn the_header_of_a_lone_records_chunk_reads_without_writing_it() {
    use std::io::{Read, Seek, SeekFrom};
    let (image, _) = ten_lone_records();
    let source = Shared::new(image);
    let handle = source.clone();
    let mut carved = CarvedEvtx::new(source).unwrap();
    let chunk = EVTX_FILE_HEADER_SIZE as u64;
    let reads = handle.reads.load(Ordering::Relaxed);
    let mut header = [0u8; 512];
    carved.seek(SeekFrom::Start(chunk)).unwrap();
    carved.read_exact(&mut header).unwrap();
    assert_eq!(
        handle.reads.load(Ordering::Relaxed),
        reads,
        "the source is not read"
    );
    let mut written = vec![0u8; EVTX_CHUNK_SIZE];
    carved.seek(SeekFrom::Start(chunk)).unwrap();
    carved.read_exact(&mut written).unwrap();
    assert!(handle.reads.load(Ordering::Relaxed) > reads);
    assert!(written[..512] == header[..]);
}

#[test]
fn a_record_with_a_bad_sector_in_it_is_not_a_lone_record() {
    // A record whose value is 9000 zeros: a bad page among them reads as zeros too, so the
    // record looks whole, but it can't be read again.
    let mut image = noise(5000, 61);
    image.extend(crafted_record(
        7,
        &crafted_instance(0x1234, 600, &[], &[(0x0e, vec![0; 9000])]),
    ));
    image.extend(noise(20_000, 62));
    let source = BadSectors {
        inner: Cursor::new(image),
        bad: 8192..8192 + 512,
    };
    let carved = CarvedEvtx::new(source).unwrap();
    assert_eq!(carved.unreadable_bytes(), 4096);
    assert!(carved.lone_records().is_empty());
    assert_eq!(carved.lone_record_losses().total(), 0);
}

#[test]
fn the_slack_past_a_bad_sector_in_a_carved_chunk_is_not_searched() {
    let log = sample("security.evtx");
    let mut image = noise(4096, 71);
    let start = image.len();
    image.extend_from_slice(&log[EVTX_FILE_HEADER_SIZE..]);
    // Chunk 25 has 19 KiB of slack. A record there, as a deleted one would be: a copy of the
    // chunk's last record with another ID.
    let chunk = 25;
    let chunk_start = start + chunk * EVTX_CHUNK_SIZE;
    let data = chunk_of(&log, chunk);
    let free = u32::from_le_bytes(data[48..52].try_into().unwrap()) as usize;
    assert!(EVTX_CHUNK_SIZE - free > 10_000);
    let &(from, to, _) = records_of_chunk(&log, chunk).last().unwrap();
    let mut deleted = data[from..to].to_vec();
    deleted[8..16].copy_from_slice(&999_999u64.to_le_bytes());
    image[chunk_start + free..][..deleted.len()].copy_from_slice(&deleted);
    let after: BTreeSet<u64> = records_of_chunk(&log, chunk)
        .into_iter()
        .filter(|&(from, _, _)| from >= 9 * CLUSTER)
        .map(|(_, _, id)| id)
        .collect();
    assert!(!after.is_empty());
    let bad = (chunk_start + 8 * CLUSTER) as u64;
    let source = BadSectors {
        inner: Cursor::new(image),
        bad: bad..bad + 512,
    };
    let carved = CarvedEvtx::new(source).unwrap();
    let lone: BTreeSet<u64> = carved
        .lone_records()
        .iter()
        .map(|record| record.event_record_id)
        .collect();
    assert_eq!(lone, after);
}

fn record_with_an_unreadable_nested_value() -> Vec<u8> {
    // A BinXML value that holds a template instance, then a token that is none. Its bytes
    // name things where they were in the record's lost chunk: written as they are into a
    // chunk of lone records, they could render as something else. The record is left out,
    // and counted.
    let mut value = crafted_instance(0x77, 600, &[], &[]);
    value.pop();
    value.push(0xff);
    crafted_record(
        5,
        &crafted_instance(0x1234, 600, &[], &[(0x21, value), (0x08, vec![1, 0, 0, 0])]),
    )
}

#[test]
fn a_record_with_a_nested_value_that_cannot_be_read_is_left_out() {
    let (lone, xml, left_out) = carve_crafted(&[record_with_an_unreadable_nested_value()]);
    assert!(lone.is_empty(), "{lone:?}");
    assert!(xml.is_empty(), "{xml:?}");
    assert_eq!(left_out.unparsable, 1, "{left_out:?}");
    assert_eq!(left_out.total(), 1, "{left_out:?}");
}

#[test]
fn planning_and_writing_losses_are_each_counted_once() {
    use evtx::rebuild::{CarveInput, Rebuild};

    let (mut image, ends) = ten_lone_records();
    image.extend(record_with_an_unreadable_nested_value());
    let source = Shared::new(image);
    let data = source.data.clone();
    let mut carved = CarvedEvtx::new(source).unwrap();
    let planned = carved.lone_record_losses();
    assert_eq!(planned.total(), 1);
    assert_eq!(planned.unparsable, 1);

    // A different record changes between planning its chunk and writing it.
    data.lock().unwrap()[ends[3] - 6] ^= 0xff;
    let rebuilt = Rebuild::new()
        .carve(CarveInput::new("image", &mut carved))
        .write_to_memory()
        .unwrap();
    let input = &rebuilt.report.inputs[0];
    let losses = carved.lone_record_losses();
    assert_eq!(losses.total(), 2);
    assert_eq!(losses.changed, 1);
    assert_eq!(losses.unparsable, 1);
    assert_eq!(input.losses.lone_records, losses);
    assert_eq!(
        (input.records, input.written, input.losses.total()),
        (11, 9, 2)
    );
}

/// The provider binaries of `samples/dlls`, whose template manifests define the event data of
/// the Security log's events.
const PROVIDER_BINARIES: [&str; 5] = [
    "adtschema.dll",
    "lsasrv.dll",
    "scesrv.dll",
    "services.exe",
    "wevtsvc.dll",
];

/// The Security log whose chunk 1 lost its first cluster (its names) in the images below.
fn security_log() -> Vec<u8> {
    sample("2-system-Security-dirty.evtx")
}

/// Chunk 1 of [`security_log`] without its first cluster, and after it, in noise, what
/// `binaries` gives.
fn headless_security_chunk_with(binaries: impl IntoIterator<Item = Vec<u8>>) -> Vec<u8> {
    let (mut image, _) = headless_chunk(&security_log(), 1, CLUSTER);
    for (i, binary) in binaries.into_iter().enumerate() {
        image.extend(binary);
        image.extend(noise(3000 + i, 20 + i as u64));
    }
    image
}

/// Where the manifest of `binary` starts, and its size as its header says.
fn manifest_in(binary: &[u8]) -> (usize, usize) {
    let at = binary.windows(4).position(|w| w == b"CRIM").unwrap();
    let size = u32::from_le_bytes(binary[at + 4..at + 8].try_into().unwrap()) as usize;
    (at, size)
}

/// The template manifest of `adtschema.dll`, the Security auditing provider.
fn adtschema_manifest() -> Vec<u8> {
    let dll = sample("dlls/adtschema.dll");
    let (at, size) = manifest_in(&dll);
    dll[at..at + size].to_vec()
}

/// Where each `TEMP` of `manifest` starts, and its size.
fn temps_of(manifest: &[u8]) -> Vec<(usize, usize)> {
    let mut temps = Vec::new();
    let ttbl = manifest.windows(4).position(|w| w == b"TTBL").unwrap();
    let count = u32::from_le_bytes(manifest[ttbl + 8..ttbl + 12].try_into().unwrap());
    let mut at = ttbl + 12;
    for _ in 0..count {
        assert_eq!(&manifest[at..at + 4], b"TEMP");
        let size = u32::from_le_bytes(manifest[at + 4..at + 8].try_into().unwrap()) as usize;
        temps.push((at, size));
        at += size;
    }
    temps
}

/// Carves `image`: gives its manifests and how many lone records got the template of their
/// event data from one. Each of those comes out as in the intact log, and all records come out.
fn carve_with_manifests(image: Vec<u8>) -> (Vec<evtx::carve::CarvedManifest>, usize) {
    let intact = intact(&security_log());
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let manifests = carved.template_manifests().to_vec();
    let lone = carved.lone_records().to_vec();
    let carved = all_json_by_id(EvtxParser::from_read_seek(carved).unwrap());
    assert_eq!(carved.len(), lone.len());
    let mut named = 0;
    for record in &lone {
        let [nested] = &record.nested_templates[..] else {
            continue;
        };
        let LoneTemplate::Matched {
            origin: TemplateOrigin::Manifest { offset, .. },
            ..
        } = *nested
        else {
            continue;
        };
        named += 1;
        assert!(manifests.iter().any(|m| m.offset == offset));
        // Its outer template (the System part) is lost: its event data comes out in a value,
        // with its names, as in the intact log.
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
        assert_eq!(binxml, expected, "{record:?}");
    }
    (manifests, named)
}

/// How many lone records got the template of their event data from a template manifest.
fn from_manifests(lone: &[evtx::carve::LoneRecord]) -> usize {
    lone.iter()
        .filter(|record| {
            matches!(
                &record.nested_templates[..],
                [LoneTemplate::Matched {
                    origin: TemplateOrigin::Manifest { .. },
                    ..
                }]
            )
        })
        .count()
}

#[test]
fn template_manifests_in_the_source_give_lost_templates() {
    let binaries = PROVIDER_BINARIES.map(|name| sample(&format!("dlls/{name}")));
    let image = headless_security_chunk_with(binaries);
    let (manifests, named) = carve_with_manifests(image.clone());
    // `scesrv.dll` has none.
    assert_eq!(manifests.len(), 4, "{manifests:?}");
    assert!(manifests.iter().all(|manifest| manifest.template_count > 0));
    assert!(named > 50, "{named}");

    // Without them, those templates are made up.
    let options = CarveOptions::new().scan(Scan::LoneRecords);
    let carved = CarvedEvtx::with_options(Cursor::new(image), options).unwrap();
    assert!(carved.template_manifests().is_empty());
    assert_eq!(from_manifests(carved.lone_records()), 0);
    let made_up = carved
        .lone_records()
        .iter()
        .filter(|record| matches!(&record.nested_templates[..], [nested] if nested.is_synthetic()))
        .count();
    assert!(made_up >= named, "{made_up} {named}");
}

#[test]
fn a_manifest_alone_gives_lost_templates() {
    // Its blob without the rest of its DLL, as a fragment of the DLL would be.
    let (manifests, named) =
        carve_with_manifests(headless_security_chunk_with([adtschema_manifest()]));
    assert_eq!(manifests.len(), 1);
    assert!(named > 50, "{named}");
}

#[test]
fn a_manifest_across_scan_blocks_is_read_again() {
    // The scan reads the source 8 MiB at a time: the manifest starts 100 KiB before the end of
    // the first block, and the block does not hold all of it.
    let mut image = headless_security_chunk_with([]);
    let start = (8 << 20) - 100_000;
    image.extend(noise(start - image.len(), 30));
    image.extend(adtschema_manifest());
    image.extend(noise(5000, 31));
    let (manifests, named) = carve_with_manifests(image);
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].offset, start as u64);
    assert!(named > 50, "{named}");
}

#[test]
fn crafted_template_manifests_do_not_break_carving() {
    let manifest = adtschema_manifest();
    let with_manifest = |blob: Vec<u8>| carve_with_manifests(headless_security_chunk_with([blob]));
    let whole = with_manifest(manifest.clone()).1;

    // A size of 4 GiB: what the source holds of it is read.
    let mut huge = manifest.clone();
    huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
    let (manifests, named) = with_manifest(huge);
    assert_eq!(manifests[0].size, u32::MAX);
    assert_eq!(named, whole);

    // Cut short, in the middle of a template, and followed by noise: the templates before it
    // are used. The one cut is listed, as the source holds bytes where it was, but those do
    // not read as a template; the header of the one after it is noise.
    let temps = temps_of(&manifest);
    let (cut_at, cut_size) = temps[temps.len() / 2];
    let cut = manifest[..cut_at + cut_size / 2].to_vec();
    let (manifests, named) = with_manifest(cut);
    assert_eq!(manifests[0].template_count, temps.len() / 2 + 1);
    assert!(0 < named && named <= whole, "{named} {whole}");

    // Cut short at the end of the source.
    let mut image = headless_security_chunk_with([]);
    image.extend_from_slice(&manifest[..manifest.len() / 3]);
    let (manifests, named) = carve_with_manifests(image);
    assert_eq!(manifests.len(), 1);
    assert!(named > 0);

    // Each template's BinXML has zeros over its second half: none of them is used, as each
    // would leave out the values of the elements it lost.
    let mut zeroed = manifest.clone();
    for &(at, size) in &temps {
        let binxml = at + 40..at + size;
        let half = binxml.start + binxml.len() / 2;
        zeroed[half..binxml.end].fill(0);
    }
    let (manifests, named) = with_manifest(zeroed);
    assert_eq!(manifests[0].template_count, temps.len());
    assert_eq!(named, 0);

    // Its provider's element count, its template table's count and a template's size are
    // huge: what holds up before them is used.
    let provider = u32::from_le_bytes(manifest[32..36].try_into().unwrap()) as usize;
    let mut corrupt = manifest.clone();
    corrupt[provider + 12..provider + 16].copy_from_slice(&u32::MAX.to_le_bytes());
    let ttbl = corrupt.windows(4).position(|w| w == b"TTBL").unwrap();
    corrupt[ttbl + 8..ttbl + 12].copy_from_slice(&u32::MAX.to_le_bytes());
    corrupt[cut_at + 4..cut_at + 8].copy_from_slice(&0xffff_0000u32.to_le_bytes());
    let (manifests, named) = with_manifest(corrupt);
    assert_eq!(manifests[0].template_count, temps.len() / 2);
    assert!(named <= whole, "{named} {whole}");

    // Its template table is gone: it lists no templates, and is not listed.
    let mut no_table = manifest.clone();
    no_table[ttbl..ttbl + 4].copy_from_slice(b"XXXX");
    let (manifests, named) = with_manifest(no_table);
    assert!(manifests.is_empty(), "{manifests:?}");
    assert_eq!(named, 0);

    // 1024 providers that are all the same one, whose 1000 elements are all the same template
    // table, which says it has 2^32 templates and holds 1000: each is listed once.
    let providers = 16 + 1024 * 20;
    let elements = providers + 20;
    let table = elements + 1000 * 8;
    let mut looping = Vec::new();
    looping.extend_from_slice(b"CRIM\0\0\0\0");
    looping.extend_from_slice(&5u16.to_le_bytes());
    looping.extend_from_slice(&1u16.to_le_bytes());
    looping.extend_from_slice(&1024u32.to_le_bytes());
    for _ in 0..1024 {
        looping.extend_from_slice(&[0x22; 16]);
        looping.extend_from_slice(&(providers as u32).to_le_bytes());
    }
    looping.extend_from_slice(b"WEVT");
    looping.extend_from_slice(&0u32.to_le_bytes());
    looping.extend_from_slice(&u32::MAX.to_le_bytes());
    looping.extend_from_slice(&u32::MAX.to_le_bytes());
    looping.extend_from_slice(&0u32.to_le_bytes());
    for _ in 0..1000 {
        looping.extend_from_slice(&(table as u32).to_le_bytes());
        looping.extend_from_slice(&0u32.to_le_bytes());
    }
    looping.extend_from_slice(b"TTBL");
    looping.extend_from_slice(&0u32.to_le_bytes());
    looping.extend_from_slice(&u32::MAX.to_le_bytes());
    for i in 0..1000u32 {
        looping.extend_from_slice(b"TEMP");
        looping.extend_from_slice(&40u32.to_le_bytes());
        looping.extend_from_slice(&[0; 16]);
        looping.extend_from_slice(&i.to_le_bytes());
        looping.extend_from_slice(&[0x44; 12]);
    }
    let len = looping.len() as u32;
    looping[4..8].copy_from_slice(&len.to_le_bytes());
    let (manifests, named) = with_manifest(looping);
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].template_count, 1000);
    assert_eq!(named, 0);
}

#[test]
fn a_manifest_cut_short_does_not_hide_the_next_one() {
    // The first 200 bytes of a manifest that says it has 2 MiB, then 4 KiB of noise, then a
    // whole manifest: that one is found too, though the first says that it holds it.
    let mut cut = adtschema_manifest()[..200].to_vec();
    cut[4..8].copy_from_slice(&(2u32 << 20).to_le_bytes());
    cut.extend(noise(4096, 40));
    cut.extend(adtschema_manifest());
    let (manifests, named) = carve_with_manifests(headless_security_chunk_with([cut]));
    let offsets: Vec<u64> = manifests.iter().map(|m| m.offset).collect();
    assert_eq!(offsets.len(), 2, "{offsets:?}");
    assert_eq!(offsets[1] - offsets[0], 200 + 4096);
    assert_eq!(manifests[0].template_count, 1);
    assert!(named > 50, "{named}");
}

#[test]
fn a_manifest_template_is_tried_after_templates_that_cannot_be_read() {
    // A template that the provider's manifest defines: <Event><Data>%1</Data></Event>, with
    // GUID 0x99 then 0x11s, as `crafted_definition` gives it.
    let name = |text: &str| -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let hash = units.iter().fold(0u32, |hash, &unit| {
            hash.wrapping_mul(65599).wrapping_add(unit.into())
        });
        let mut out = (hash as u16).to_le_bytes().to_vec();
        out.extend_from_slice(&(units.len() as u16).to_le_bytes());
        out.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        out.extend_from_slice(&[0, 0]);
        out
    };
    let mut binxml = vec![0x0f, 0x01, 0x01, 0x00];
    for element in ["Event", "Data"] {
        binxml.extend_from_slice(&[0x01, 0xff, 0xff, 0, 0, 0, 0]);
        binxml.extend(name(element));
        binxml.push(0x02);
    }
    binxml.extend_from_slice(&[0x0d, 0x00, 0x00, 0x01, 0x04, 0x04, 0x00]);
    let mut guid = 0x99u32.to_le_bytes().to_vec();
    guid.extend_from_slice(&[0x11; 12]);
    let temp_size = (40 + binxml.len()) as u32;
    let mut manifest = Vec::new();
    manifest.extend_from_slice(b"CRIM\0\0\0\0");
    manifest.extend_from_slice(&5u16.to_le_bytes());
    manifest.extend_from_slice(&1u16.to_le_bytes());
    manifest.extend_from_slice(&1u32.to_le_bytes());
    manifest.extend_from_slice(&[0x22; 16]);
    manifest.extend_from_slice(&36u32.to_le_bytes());
    manifest.extend_from_slice(b"WEVT");
    manifest.extend_from_slice(&28u32.to_le_bytes());
    manifest.extend_from_slice(&u32::MAX.to_le_bytes());
    manifest.extend_from_slice(&1u32.to_le_bytes());
    manifest.extend_from_slice(&0u32.to_le_bytes());
    manifest.extend_from_slice(&64u32.to_le_bytes());
    manifest.extend_from_slice(&0u32.to_le_bytes());
    manifest.extend_from_slice(b"TTBL");
    manifest.extend_from_slice(&(12 + temp_size).to_le_bytes());
    manifest.extend_from_slice(&1u32.to_le_bytes());
    manifest.extend_from_slice(b"TEMP");
    manifest.extend_from_slice(&temp_size.to_le_bytes());
    manifest.extend_from_slice(&[0; 16]);
    manifest.extend_from_slice(&guid);
    manifest.extend(binxml);
    let len = manifest.len() as u32;
    manifest[4..8].copy_from_slice(&len.to_le_bytes());

    // Six records that define that template themselves, with a name that can't be read (its
    // reference points past the source), so that neither their own definition nor that of
    // the others can be used: each gives a candidate that can't be read.
    let mut element = vec![0x01, 0xff, 0xff, 0, 0, 0, 0];
    element.extend_from_slice(&u32::MAX.to_le_bytes());
    element.extend_from_slice(&[0x02, 0x0d, 0, 0, 0x01, 0x04, 0x00]);
    let definition = crafted_definition(0x99, element.len() as u32, &element);
    let text: Vec<u8> = "text".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut image = noise(40_000, 50);
    for id in 1..=6u64 {
        let instance = crafted_instance(0x99, 0x8000, &definition, &[(0x01, text.clone())]);
        image.extend(crafted_record(id, &instance));
        image.extend(noise(300, 50 + id));
    }
    image.extend(manifest);
    image.extend(noise(300, 60));
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    let lone = carved.lone_records().to_vec();
    assert_eq!(lone.len(), 6);
    for record in &lone {
        assert!(
            matches!(
                record.template,
                LoneTemplate::Matched {
                    origin: TemplateOrigin::Manifest { .. },
                    ..
                }
            ),
            "{record:?}"
        );
    }
    let mut parser = EvtxParser::from_read_seek(carved).unwrap();
    for record in parser.records() {
        let xml = record.unwrap().data;
        assert!(xml.contains("<Data>text</Data>"), "{xml}");
    }
}

#[test]
fn many_fake_template_manifests_carve_in_linear_time() {
    // 48 MiB of small manifests that hold up, each with a template that holds up (the same
    // GUID in each), 128 bytes apart.
    let mut fake = Vec::new();
    fake.extend_from_slice(b"CRIM");
    fake.extend_from_slice(&128u32.to_le_bytes());
    fake.extend_from_slice(&5u16.to_le_bytes());
    fake.extend_from_slice(&1u16.to_le_bytes());
    fake.extend_from_slice(&1u32.to_le_bytes());
    fake.extend_from_slice(&[0x33; 16]);
    fake.extend_from_slice(&36u32.to_le_bytes());
    fake.extend_from_slice(b"WEVT");
    fake.extend_from_slice(&28u32.to_le_bytes());
    fake.extend_from_slice(&u32::MAX.to_le_bytes());
    fake.extend_from_slice(&1u32.to_le_bytes());
    fake.extend_from_slice(&0u32.to_le_bytes());
    fake.extend_from_slice(&64u32.to_le_bytes());
    fake.extend_from_slice(&0u32.to_le_bytes());
    fake.extend_from_slice(b"TTBL");
    fake.extend_from_slice(&52u32.to_le_bytes());
    fake.extend_from_slice(&1u32.to_le_bytes());
    fake.extend_from_slice(b"TEMP");
    fake.extend_from_slice(&40u32.to_le_bytes());
    fake.extend_from_slice(&[0x44; 32]);
    fake.resize(128, 0);
    let mut image = headless_security_chunk_with([]);
    for _ in 0..(48 << 20) / 128 {
        image.extend_from_slice(&fake);
    }
    // Magics alone, which cost a look each.
    for _ in 0..(16 << 20) / 8 {
        image.extend_from_slice(b"CRIM\0\0\0\0");
    }
    let started = std::time::Instant::now();
    let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
    // Only the first 2^16 are kept.
    assert_eq!(carved.template_manifests().len(), 1 << 16);
    assert!(
        carved
            .template_manifests()
            .iter()
            .all(|m| m.template_count == 1)
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
}

#[test]
fn a_rebuild_writes_a_lone_record_as_its_first_read_found_it() {
    // Record 4 changes in the source after the rebuild first reads its chunk. The rebuild
    // keeps the chunks of lone records that it read first, so it writes the record as it was
    // found then, and does not read the source again. (A chunk that is not kept is read again,
    // and a record that changed is lost: a unit test in `src/rebuild.rs` checks that.)
    use evtx::rebuild::{CarveInput, Rebuild};
    let (image, ends) = ten_lone_records();
    let source = Shared::new(image);
    let flip = source.flip.clone();
    let mut carved = CarvedEvtx::new(source).unwrap();
    assert_eq!(carved.lone_records().len(), 10);
    *flip.lock().unwrap() = Some((ends[3] - 4 - 1 - 1, 1));
    let rebuilt = Rebuild::new()
        .threads(1)
        .carve(CarveInput::new("image", &mut carved))
        .write_to_memory()
        .unwrap();
    let input = &rebuilt.report.inputs[0];
    let left = *flip.lock().unwrap();
    assert_eq!(left, Some((ends[3] - 4 - 1 - 1, 0)), "read again");
    assert_eq!(input.records, 10, "{input:?}");
    assert_eq!(input.written, 10, "{input:?}");
    assert_eq!(input.losses.total(), 0, "{input:?}");
    let written: u64 = rebuilt.report.files().map(|file| file.records).sum();
    assert_eq!(written, 10);
}

#[test]
fn a_rebuild_that_checks_crc32s_keeps_a_chunk_of_lone_records_with_one_left_out() {
    // The chunk keeps the header planned for it, whose CRC32 no longer matches once a record
    // is left out: the carve wrote that header, so its CRC32 says nothing about the source.
    use evtx::rebuild::{CarveInput, Rebuild};
    let (image, ends) = ten_lone_records();
    let source = Shared::new(image);
    let data = source.data.clone();
    let mut carved = CarvedEvtx::new(source).unwrap();
    data.lock().unwrap()[ends[3] - 4 - 1 - 1] ^= 0xff;
    let rebuilt = Rebuild::new()
        .validate_checksums(true)
        .carve(CarveInput::new("image", &mut carved))
        .write_to_memory()
        .unwrap();
    let input = &rebuilt.report.inputs[0];
    assert_eq!(input.unreadable_chunks, 0, "{input:?}");
    assert_eq!(input.records, 10, "{input:?}");
    assert_eq!(input.written, 9, "{input:?}");
    assert_eq!(input.losses.lone_records.changed, 1, "{input:?}");
}

#[test]
fn copies_with_different_slack_keep_deleted_records() {
    let log = sample("security.evtx");
    let chunk = chunk_of(&log, 25);
    let free = u32::from_le_bytes(chunk[48..52].try_into().unwrap()) as usize;
    let &(start, end, _) = records_of_chunk(&log, 25).last().unwrap();
    let mut other = chunk.to_vec();
    other[free..free + end - start].copy_from_slice(&chunk[start..end]);
    other[free + 8..free + 16].copy_from_slice(&999_999u64.to_le_bytes());
    // A shorter copy can still hold an entire deleted event.
    let short = &other[..free + end - start];
    let mut longer = chunk[..short.len() + 512].to_vec();
    longer[free..].fill(0x5a);
    for (image, expected) in [
        (
            [chunk, &other, chunk, &other].concat(),
            vec![0, chunk.len() as u64],
        ),
        ([chunk, short].concat(), vec![0, chunk.len() as u64]),
        ([short, chunk].concat(), vec![0, short.len() as u64]),
        ([short, chunk, chunk].concat(), vec![0, short.len() as u64]),
        ([chunk, short, short].concat(), vec![0, chunk.len() as u64]),
        ([short, &longer].concat(), vec![0]),
        ([&longer, short].concat(), vec![longer.len() as u64]),
        (
            [&longer[..], short, chunk].concat(),
            vec![longer.len() as u64, (longer.len() + short.len()) as u64],
        ),
    ] {
        let carved = CarvedEvtx::new(Cursor::new(image)).unwrap();
        let offsets = carved.chunk_offsets().to_vec();
        assert!(carved.lone_records().is_empty(), "{expected:?}");
        let mut parser = EvtxParser::from_read_seek(carved)
            .unwrap()
            .with_configuration(ParserSettings::new().recover_records(true));
        let recovered = parser
            .records()
            .map(Result::unwrap)
            .filter(|record| record.event_record_id == 999_999)
            .count();
        assert_eq!(recovered, 1);
        assert_eq!(offsets, expected);
    }
}
