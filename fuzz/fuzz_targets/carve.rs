#![no_main]

use evtx::EvtxParser;
use evtx::carve::{CarveOptions, CarvedEvtx, ChunkOrigin};
use evtx::rebuild::{CarveInput, EvtxInput, Rebuild};
use libfuzzer_sys::fuzz_target;
use std::io::{Cursor, Read};

// Raw data to carve chunks from, raw or NTFS-compressed (LZNT1), with chunks split across
// fragments put together, lone records and the template manifests they find templates in,
// and each record carved as JSON. Then the data rebuilt, as a carve and as an EVTX file,
// whose header can be damaged: each input's counts balance. A carve on two threads, which
// decodes compressed chunks ahead of the scan, finds the same as on one.
fuzz_target!(|data: &[u8]| {
    let carve = |threads| {
        let options = CarveOptions::new().threads(threads);
        CarvedEvtx::with_options(Cursor::new(data.to_vec()), options)
    };
    let Ok(mut carved) = carve(1) else {
        return;
    };
    let mut two = carve(2).expect("a carve on two threads fails where one on one does not");
    assert_eq!(two.chunk_offsets(), carved.chunk_offsets());
    assert!(two.chunk_origins().eq(carved.chunk_origins()));
    assert_eq!(two.lone_records(), carved.lone_records());
    assert_eq!(two.template_manifests(), carved.template_manifests());
    assert_eq!(two.lone_record_losses(), carved.lone_record_losses());
    assert_eq!(two.unreadable_bytes(), carved.unreadable_bytes());
    let mut file_two = Vec::new();
    let mut file_one = Vec::new();
    two.read_to_end(&mut file_two).unwrap();
    carved.read_to_end(&mut file_one).unwrap();
    assert!(file_two == file_one, "the virtual files differ");
    std::io::Seek::rewind(&mut carved).unwrap();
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
