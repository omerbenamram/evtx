#![deny(unused_must_use)]
#![forbid(unsafe_code)]
#![allow(clippy::upper_case_acronyms)]
// Don't allow dbg! prints in release.
#![cfg_attr(not(debug_assertions), deny(clippy::dbg_macro))]
#[macro_use]
extern crate bitflags;

pub use evtx_chunk::{
    ChunkFlags, EVTX_CHUNK_HEADER_SIZE, EvtxChunk, EvtxChunkData, EvtxChunkHeader, IterChunkRecords,
};
pub use evtx_file_header::{EvtxFileHeader, HeaderFlags};
pub use evtx_parser::{
    EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE, EvtxParser, IntoIterChunks, IterChunks, ParserSettings,
};
#[doc(hidden)]
pub use evtx_parser::{RenderFormat, RenderOptions, RenderedChunk, RenderedChunkItem};
pub use evtx_record::{
    EvtxRecord, EvtxRecordHeader, Offset, RecordId, SerializedEvtxRecord, Timestamp,
};
pub use guid::Guid;
pub use utils::utf16::{Utf16LeDecodeError, Utf16LeSlice};

pub mod binxml;
pub mod carve;
pub mod err;
pub mod model;
pub mod mta;
pub mod rebuild;

// Optional: PE resource parsing to extract WEVT_TEMPLATE blobs (see issue #103).
#[cfg(feature = "wevt_templates")]
pub mod wevt_templates;

mod evtx_chunk;
mod evtx_file_header;
mod evtx_parser;
mod evtx_record;
mod guid;
mod rewrite;
mod string_cache;
mod utils;

pub type ChunkOffset = u32;

/// Code page used to decode EVTX `AnsiString` values.
///
/// This is an [`encoding_rs::Encoding`]. The default is
/// [`encoding_rs::WINDOWS_1252`]. Pass another ASCII-compatible encoding, such
/// as `encoding_rs::WINDOWS_1251`, when the log was written with a different
/// system ANSI code page.
pub type AnsiCodec = &'static encoding_rs::Encoding;

// For tests, we only initialize logging once.
#[cfg(test)]
use std::sync::Once;

#[cfg(test)]
static LOGGER_INIT: Once = Once::new();

use crc32fast::Hasher;

#[inline]
pub fn checksum_ieee(data: &[u8]) -> u32 {
    let mut hasher = Hasher::new();
    hasher.update(data);
    hasher.finalize()
}

// Rust runs the tests concurrently, so unless we synchronize logging access
// it will crash when attempting to run `cargo test` with some logging facilities.
#[cfg(test)]
pub(crate) fn ensure_env_logger_initialized() {
    use std::io::Write;

    LOGGER_INIT.call_once(|| {
        let mut builder = env_logger::Builder::from_default_env();
        builder
            .format(|buf, record| writeln!(buf, "[{}] - {}", record.level(), record.args()))
            .init();
    });
}

// Cannot use `cfg(test)` here since `rustdoc` won't look at it.
#[cfg(debug_assertions)]
mod test_readme {
    macro_rules! calculated_doc {
        ($doc:expr_2021, $id:ident) => {
            #[doc = $doc]
            enum $id {}
        };
    }

    calculated_doc!(include_str!("../README.md"), _DoctestReadme);
}
