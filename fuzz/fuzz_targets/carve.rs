#![no_main]

use evtx::EvtxParser;
use evtx::carve::CarvedEvtx;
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
    for (n, chunk) in carved.chunks().enumerate() {
        let extents = carved.chunk_extents(n).unwrap();
        assert_eq!(chunk.reassembled, extents.len() > 1);
        if let Some(compressed) = chunk.compressed {
            let len: u64 = extents.iter().map(|extent| extent.end - extent.start).sum();
            assert_eq!(compressed.compressed_len, len);
        }
    }
    let Ok(mut parser) = EvtxParser::from_read_seek(carved) else {
        return;
    };
    for record in parser.records_json() {
        let _ = record;
    }
});
