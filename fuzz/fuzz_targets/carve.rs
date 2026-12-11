#![no_main]

use evtx::EvtxParser;
use evtx::carve::{CarvedEvtx, ChunkOrigin};
use evtx::rebuild::{CarveInput, EvtxInput, Rebuild};
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

// Raw data to carve chunks from, raw or NTFS-compressed (LZNT1), with chunks split across
// fragments put together, lone records and the template manifests they find templates in,
// and each record carved as JSON. Then the data rebuilt, as a carve and as an EVTX file,
// whose header can be damaged: each input's counts balance.
fuzz_target!(|data: &[u8]| {
    let Ok(mut carved) = CarvedEvtx::new(Cursor::new(data.to_vec())) else {
        return;
    };
    let _ = carved.template_manifests().len();
    let _ = carved.lone_record_losses().total();
    let carved_chunks = carved.chunk_offsets().len();
    let mut count = 0;
    for (n, origin) in carved.chunk_origins().enumerate() {
        count += 1;
        assert_eq!(Some(origin), carved.chunk_origin(n));
        match origin {
            ChunkOrigin::Carved(chunk) => {
                assert!(n < carved_chunks);
                assert_eq!(chunk.offset, carved.chunk_offsets()[n]);
                match chunk.compression {
                    None => assert_eq!(chunk.extents[0].start, chunk.offset),
                    Some(compression) => {
                        let len: u64 = chunk.extents.iter().map(|e| e.end - e.start).sum();
                        assert!(compression.compressed_len <= len);
                    }
                }
            }
            ChunkOrigin::LoneRecords => assert!(n >= carved_chunks),
            _ => {}
        }
    }
    assert!(count >= carved_chunks);
    if let Ok(mut parser) = EvtxParser::from_read_seek(&mut carved) {
        for record in parser.records_json() {
            let _ = record;
        }
    }
    let Ok(rebuilt) = Rebuild::new()
        .threads(1)
        .carve(CarveInput::new("carve", &mut carved))
        .evtx(EvtxInput::from_reader("file", Cursor::new(data)))
        .write_to_memory()
    else {
        return;
    };
    let report = &rebuilt.report;
    for input in &report.inputs {
        assert_eq!(
            input.records,
            input.written + input.duplicates + input.losses.total()
        );
    }
    assert_eq!(rebuilt.files.len(), report.files().count());
});
