use crate::fixtures::*;
use evtx::err::{ChunkError, DeserializationError, EvtxError};
use evtx::{EvtxChunkData, EvtxParser, FileTime, ParserSettings, RenderedChunkItem, Timestamp};
use std::path::Path;
use std::sync::Arc;

/// (live, recovered) counts via the record iterator and the CLI's chunk renderer.
fn counts(path: impl AsRef<Path>, recover: bool) -> [(usize, usize); 2] {
    let settings = ParserSettings::new().recover_records(recover);
    let mut parser = EvtxParser::from_path(path)
        .unwrap()
        .with_configuration(settings);

    let records: Vec<_> = parser.records_json().filter_map(Result::ok).collect();
    let recovered = records.iter().filter(|r| r.recovered).count();

    let (mut ok, mut banners) = (0, 0);
    for chunk in parser.chunks_json_bytes(true) {
        let text = String::from_utf8(chunk.data).unwrap();
        banners += text.lines().filter(|l| l.ends_with("(recovered)")).count();
        ok += chunk
            .items
            .iter()
            .filter(|i| matches!(i, RenderedChunkItem::Record { .. }))
            .count();
    }

    [
        (records.len() - recovered, recovered),
        (ok - banners, banners),
    ]
}

#[test]
fn recovers_records_from_cleared_chunk() {
    // Chunk header reset (`free_space_offset` 512), old records still in the data area.
    let path = samples_dir().join("Microsoft-Windows-WorkFolders%4WHC.evtx");
    assert_eq!(counts(&path, false), [(0, 0); 2]);
    assert_eq!(counts(&path, true), [(0, 2); 2]);

    let mut parser = EvtxParser::from_path(&path)
        .unwrap()
        .with_configuration(ParserSettings::new().recover_records(true));
    let ids: Vec<_> = parser
        .records_json_value()
        .map(|r| r.unwrap())
        .map(|r| {
            (
                r.event_record_id,
                r.data["Event"]["System"]["EventID"].clone(),
            )
        })
        .collect();
    insta::assert_debug_snapshot!(ids);
}

#[test]
fn recovers_records_from_chunk_slack() {
    // Has corrupt live records: the walk resyncs past them and the 21 records it finds
    // before `free_space_offset` stay live, with or without recovery.
    let path = sample_with_a_bad_checksum_2();
    assert_eq!(counts(&path, false), [(1795, 0); 2]);
    assert_eq!(counts(&path, true), [(1795, 245); 2]);
}

#[test]
fn resyncs_on_records_the_chunk_header_describes() {
    // Chunks 0 and 13 end with a 16 KiB block from the log's next pass over them. Past the
    // corrupt record where that block starts, its records have IDs outside the chunk header's
    // range, so they are stale. The first one in chunk 13 starts inside that corrupt record.
    let path = sample_with_a_bad_checksum();
    assert_eq!(counts(&path, false), [(1910, 0); 2]);
    assert_eq!(counts(&path, true), [(1910, 57); 2]);
}

#[test]
fn resyncs_past_zeroed_records() {
    // A zeroed 16 KiB block inside chunk 7's live area took records 47641 to 47674; the walk
    // picks up again at 47675.
    //
    // Chunks 6 and 10 lost their headers to such blocks, and hold 15 and 67 whole records
    // after them. Those can't be read: the block also took each chunk's first record, which
    // held the template that they all use.
    let path = sample_with_a_bad_chunk_magic();
    assert_eq!(counts(&path, false), [(301, 0); 2]);
    assert_eq!(counts(&path, true), [(301, 50); 2]);
}

#[test]
fn recovers_records_from_a_chunk_without_its_header() {
    // Chunk 1 holds records 92 to 177. Its header is overwritten, its records are whole.
    let mut evtx = std::fs::read(regular_sample()).unwrap();
    let chunk = EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE;
    evtx[chunk..chunk + EVTX_CHUNK_HEADER_SIZE].fill(0xff);
    // Bytes that aren't a chunk after the last one are still the end of the log.
    evtx.extend([0xff; 1000]);

    for (recover, threads) in [(false, 1), (true, 1), (true, 4)] {
        let settings = ParserSettings::new()
            .recover_records(recover)
            .num_threads(threads);
        let mut parser = EvtxParser::from_buffer(evtx.clone())
            .unwrap()
            .with_configuration(settings);
        let (mut live, mut recovered, mut errors) = (vec![], vec![], vec![]);
        for record in parser.records_json() {
            match record {
                Ok(record) if record.recovered => recovered.push(record.event_record_id),
                Ok(record) => live.push(record.event_record_id),
                Err(error) => errors.push(error),
            }
        }

        let others: Vec<u64> = (1..=91).chain(178..=2261).collect();
        assert_eq!(live, others);
        let in_chunk: Vec<u64> = (92..=177).collect();
        assert_eq!(recovered, if recover { in_chunk } else { vec![] });
        // The chunk is reported either way: its records come without the header's word on
        // which of them are live.
        assert!(
            matches!(
                &errors[..],
                [EvtxError::FailedToParseChunk { chunk_id: 1, source }]
                    if matches!(source.as_ref(), ChunkError::FailedToParseChunkHeader(
                        DeserializationError::InvalidEvtxChunkMagic { magic }
                    ) if *magic == [0xff; 8])
            ),
            "{errors:?}"
        );
    }

    // The chunk renderer, which `evtx_dump` uses, does the same.
    let settings = ParserSettings::new().recover_records(true);
    let mut parser = EvtxParser::from_buffer(evtx)
        .unwrap()
        .with_configuration(settings);
    let (mut recovered, mut failed) = (0, 0);
    for chunk in parser.chunks_json_bytes(true) {
        let text = String::from_utf8(chunk.data).unwrap();
        recovered += text.lines().filter(|l| l.ends_with("(recovered)")).count();
        failed += chunk
            .items
            .iter()
            .filter(|i| matches!(i, RenderedChunkItem::Failed(_)))
            .count();
    }
    assert_eq!((recovered, failed), (86, 1));
}

#[test]
fn a_chunk_without_its_header_fails_whatever_reads_it() {
    let mut evtx = std::fs::read(regular_sample()).unwrap();
    evtx[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + 8].fill(0);
    let mut parser = EvtxParser::from_buffer(evtx)
        .unwrap()
        .with_configuration(ParserSettings::new().recover_records(true));
    let mut data = parser
        .chunks()
        .filter_map(Result::ok)
        .find(|chunk| chunk.number == Some(0))
        .unwrap();
    assert!(!data.validate_checksum());
    assert!(!data.validate_header_checksum());
    assert!(!data.validate_data_checksum());
    assert!(EvtxChunkData::new(data.data.clone(), false).is_err());

    // The chunk error comes first, even when all its records survived.
    {
        let mut chunk = data
            .parse(Arc::new(ParserSettings::new().recover_records(true)))
            .unwrap();
        let mut records = chunk.iter();
        assert!(matches!(
            records.next(),
            Some(Err(EvtxError::FailedToParseChunk { chunk_id: 0, .. }))
        ));
        assert!(records.next().unwrap().unwrap().recovered);
    }

    // Read with settings that don't recover records, it still says that it failed.
    let mut chunk = data.parse(Arc::new(ParserSettings::new())).unwrap();
    let records: Vec<_> = chunk.iter().collect();
    assert!(
        matches!(
            &records[..],
            [Err(EvtxError::FailedToParseChunk { chunk_id: 0, .. })]
        ),
        "{} records",
        records.len()
    );
}

/// security.evtx with its second record's header changed by `damage`, and where that record
/// starts in the file.
fn with_a_damaged_second_record(damage: impl FnOnce(&mut [u8])) -> (Vec<u8>, usize) {
    let mut evtx = std::fs::read(regular_sample()).unwrap();
    let first = 4096 + 512;
    let size = u32::from_le_bytes(evtx[first + 4..first + 8].try_into().unwrap());
    let second = first + size as usize;
    damage(&mut evtx[second..second + 24]);
    (evtx, second)
}

#[test]
fn record_errors_say_where_the_record_is() {
    let (evtx, in_file) = with_a_damaged_second_record(|header| header[..4].fill(0xff));
    let offset = (in_file - 4096) as u64;

    let mut parser = EvtxParser::from_buffer(evtx).unwrap();
    let errors: Vec<_> = parser.records().filter_map(Result::err).collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let EvtxError::FailedToReadRecordAt {
        chunk: Some(0),
        offset: at,
        source,
    } = &errors[0]
    else {
        panic!("{:?}", errors[0]);
    };
    assert_eq!(*at, offset);
    assert!(matches!(
        **source,
        EvtxError::DeserializationError(DeserializationError::InvalidEvtxRecordHeaderMagic { .. })
    ));
    assert_eq!(
        errors[0].to_string(),
        format!(
            "Failed to read the record at offset {offset:#x} of chunk 0 (file offset {in_file:#x})"
        )
    );

    // A chunk that the parser read knows its number when it is parsed on its own.
    let mut data = parser.chunks().next().unwrap().unwrap();
    assert_eq!(data.number, Some(0));
    let mut chunk = data.parse(Arc::new(ParserSettings::new())).unwrap();
    let error = chunk.iter().find_map(Result::err).unwrap();
    assert_eq!(error.to_string(), errors[0].to_string());
    drop(chunk);

    // A chunk built from its bytes doesn't.
    let mut data = EvtxChunkData::new(data.data, false).unwrap();
    assert_eq!(data.number, None);
    let mut chunk = data.parse(Arc::new(ParserSettings::new())).unwrap();
    let error = chunk.iter().find_map(Result::err).unwrap();
    assert_eq!(
        error.to_string(),
        format!("Failed to read the record at offset {offset:#x} of its chunk")
    );
}

#[test]
fn a_record_with_any_header_time_is_found_past_damage() {
    let log = sample("new-user-security.evtx");
    let expected: Vec<u64> = json_by_id(EvtxParser::from_buffer(log.clone()).unwrap())
        .into_keys()
        .collect();
    let second = EVTX_FILE_HEADER_SIZE + records_in(chunk_of(&log, 0))[1].start;
    for filetime in [i64::MAX as u64, u64::MAX] {
        // The second record can't be read, and the third is the next one after it.
        let mut evtx = with_header_time(&log, 2, filetime);
        evtx[second..second + 4].fill(0xff);
        let records: Vec<_> = EvtxParser::from_buffer(evtx)
            .unwrap()
            .records_json()
            .map(|record| record.ok().map(|record| record.event_record_id))
            .collect();
        let expected = [
            Some(expected[0]),
            None,
            Some(expected[2]),
            Some(expected[3]),
        ];
        assert_eq!(records, expected, "FILETIME {filetime:#x}");
    }
}

#[test]
fn a_stale_record_with_any_header_time_is_recovered() {
    // The chunk's two records are stale: its header was reset.
    let mut evtx = sample("Microsoft-Windows-WorkFolders%4WHC.evtx");
    let first = EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_HEADER_SIZE;
    assert!(evtx[first..].starts_with(EVTX_RECORD_MAGIC));
    let recover = |evtx: Vec<u8>| -> Vec<_> {
        let settings = ParserSettings::new().recover_records(true);
        let mut parser = EvtxParser::from_buffer(evtx)
            .unwrap()
            .with_configuration(settings);
        parser.records_json().map(Result::unwrap).collect()
    };
    let mut expected = recover(evtx.clone());
    assert_eq!(expected.len(), 2);
    evtx[first + 16..first + 24].fill(0xff);
    expected[0].timestamp = Timestamp::MAX;
    expected[0].filetime = FileTime(u64::MAX);
    assert_eq!(recover(evtx), expected);
}

#[test]
fn record_errors_name_the_chunk_in_the_file() {
    // The walk starts at the chunk with the oldest records, but errors name chunks by their
    // place in the file: the zeroed block is in chunk 7, at file offset 0x73060.
    for threads in [1, 4] {
        let settings = ParserSettings::new().num_threads(threads);
        let mut parser = EvtxParser::from_path(sample_with_a_bad_chunk_magic())
            .unwrap()
            .with_configuration(settings);
        let errors: Vec<_> = parser
            .records()
            .filter_map(Result::err)
            .map(|error| error.to_string())
            .filter(|error| error.starts_with("Failed to read the record"))
            .collect();
        assert_eq!(
            errors,
            ["Failed to read the record at offset 0x2060 of chunk 7 (file offset 0x73060)"]
        );
    }

    // So do the chunks that `chunks()` returns, in record order, each parsed on its own.
    let mut parser = EvtxParser::from_path(sample_with_a_bad_chunk_magic()).unwrap();
    let settings = Arc::new(ParserSettings::new());
    let mut errors = vec![];
    for data in parser.chunks() {
        let Ok(mut data) = data else { continue };
        let Ok(mut chunk) = data.parse(Arc::clone(&settings)) else {
            continue;
        };
        errors.extend(
            chunk
                .iter()
                .filter_map(Result::err)
                .map(|error| error.to_string())
                .filter(|error| error.starts_with("Failed to read the record")),
        );
    }
    assert_eq!(
        errors,
        ["Failed to read the record at offset 0x2060 of chunk 7 (file offset 0x73060)"]
    );
}
