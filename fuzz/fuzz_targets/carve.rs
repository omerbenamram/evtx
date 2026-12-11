#![no_main]

use evtx::EvtxParser;
use evtx::carve::CarvedEvtx;
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

// Raw data to carve chunks from, raw or NTFS-compressed (LZNT1), with chunks split across
// fragments put together, and each record carved as JSON.
fuzz_target!(|data: &[u8]| {
    let Ok(carved) = CarvedEvtx::new(Cursor::new(data.to_vec())) else {
        return;
    };
    for (n, chunk) in carved.chunks().enumerate() {
        assert_eq!(chunk.reassembled, carved.chunk_fragments(n).is_some());
    }
    let Ok(mut parser) = EvtxParser::from_read_seek(carved) else {
        return;
    };
    for record in parser.records_json() {
        let _ = record;
    }
});
