#![no_main]

use evtx::EvtxParser;
use evtx::carve::{CarvedEvtx, ChunkOrigin};
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

// Raw data to carve chunks from, raw or NTFS-compressed (LZNT1), with chunks split across
// fragments put together, lone records and the template manifests they find templates in,
// and each record carved as JSON.
fuzz_target!(|data: &[u8]| {
    let Ok(carved) = CarvedEvtx::new(Cursor::new(data.to_vec())) else {
        return;
    };
    let _ = carved.template_manifests().len();
    let _ = carved.lone_record_losses().total();
    let carved_chunks = carved.chunk_offsets().len() as u64;
    for n in 0..carved.chunk_count() {
        match carved.chunk_origin(n).unwrap() {
            ChunkOrigin::Raw {
                offset, extents, ..
            } => {
                assert!(n < carved_chunks);
                assert_eq!(extents[0].start, offset);
            }
            ChunkOrigin::Lznt1 {
                extents,
                compressed_len,
                ..
            } => {
                assert!(n < carved_chunks);
                let len: u64 = extents.iter().map(|extent| extent.end - extent.start).sum();
                assert!(compressed_len <= len);
            }
            ChunkOrigin::LoneRecords => assert!(n >= carved_chunks),
            _ => {}
        }
    }
    assert!(carved.chunk_origin(carved.chunk_count()).is_none());
    let Ok(mut parser) = EvtxParser::from_read_seek(carved) else {
        return;
    };
    for record in parser.records_json() {
        let _ = record;
    }
});
