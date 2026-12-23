//! A chunk's header, and its records.

use crate::bytes::{Error, Res, array, fail, u32_at, u64_at};
use crate::exec::Renderer;
use crate::out::Out;
use crate::program::MAX_OUTPUT;
use crate::text;
use crate::tree::MAX_NODES;

/// The size of a chunk, and of its header.
pub const CHUNK: usize = 0x10000;
pub const CHUNK_HEADER: usize = 512;
const RECORD_HEADER: usize = 24;
/// A record's header, and the copy of its size at its end.
const SMALLEST_RECORD: usize = RECORD_HEADER + 4;

/// What the records of one chunk may be written as, and be built from, in all.
const MAX_CHUNK_OUTPUT: usize = 4 * MAX_OUTPUT;
const MAX_CHUNK_NODES: usize = 4 * MAX_NODES;

/// How the records are written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Indented, each after a line with its number.
    Xml,
    /// One to a line.
    Jsonl,
}

/// A chunk's header.
#[derive(Clone, Copy)]
pub struct Header {
    pub first_id: u64,
    last_id: u64,
    last_record: u32,
    free_space: u32,
}

impl Header {
    pub fn read(chunk: &[u8]) -> Res<Header> {
        if chunk.len() < CHUNK_HEADER {
            return fail("a chunk that ends in its header", chunk.len());
        }
        if !chunk.starts_with(b"ElfChnk\0") {
            return fail("no chunk header", 0);
        }
        let long = |at| u64_at(chunk, at).unwrap_or(0);
        let word = |at| u32_at(chunk, at).unwrap_or(0);
        Ok(Header {
            first_id: long(24),
            last_id: long(32),
            last_record: word(44),
            free_space: word(48),
        })
    }

    pub fn has_ids(&self) -> bool {
        self.first_id <= self.last_id
    }
}

/// A record's place in its chunk.
#[derive(Clone, Copy)]
struct Record {
    id: u64,
    /// Where its tokens are.
    start: usize,
    len: usize,
    end: usize,
}

/// Whether the time is one that the Rust parser's time type can hold.
fn is_time(filetime: u64) -> bool {
    filetime / 10_000_000 <= 253_402_207_200 + 11_644_473_600
}

/// A record's header: its size and its number.
fn record_header(data: &[u8], at: usize) -> Res<(usize, u64)> {
    let Some(header) = array::<RECORD_HEADER>(data, at) else {
        return fail("a truncated record", at);
    };
    if !header.starts_with(b"**\0\0") {
        return fail("no record header", at);
    }
    if !is_time(u64_at(&header, 16).unwrap_or(0)) {
        return fail("a record with an impossible time", at);
    }
    let size = u32_at(&header, 4).unwrap_or(0) as usize;
    Ok((size, u64_at(&header, 8).unwrap_or(0)))
}

fn record_at(data: &[u8], at: usize) -> Res<Record> {
    let (size, id) = record_header(data, at)?;
    if size < SMALLEST_RECORD {
        return fail("a record shorter than its header", at);
    }
    let start = at + RECORD_HEADER;
    let len = size - SMALLEST_RECORD;
    if len > data.len() - start {
        return fail("a record that ends after its chunk", at);
    }
    Ok(Record {
        id,
        start,
        len,
        end: at + size,
    })
}

/// The next whole record from `from` on, after one that can't be read.
fn find_record(data: &[u8], header: &Header, live_end: usize, from: usize) -> Option<usize> {
    let end = live_end.min(header.last_record as usize + 4);
    for at in from..end.saturating_sub(3) {
        if data[at] != b'*' {
            continue;
        }
        let Ok((size, id)) = record_header(data, at) else {
            continue;
        };
        if size >= SMALLEST_RECORD
            && at + size <= live_end
            && u32_at(data, at + size - 4) == Some(size as u32)
            && (!header.has_ids() || id >= header.first_id && id <= header.last_id)
        {
            return Some(at);
        }
    }
    None
}

/// Whether what can't be read at `at` is no record at all, but space that wasn't used.
fn is_blank(data: &[u8], at: usize) -> bool {
    match array::<RECORD_HEADER>(data, at) {
        Some(header) => header.starts_with(&[0; 4]),
        None => data.len() == CHUNK || data[at..].iter().all(|&byte| byte == 0),
    }
}

/// Writes the records of chunks, one chunk after another.
pub struct Writer {
    format: Format,
    renderer: Renderer,
}

impl Writer {
    pub fn new(format: Format) -> Writer {
        Writer {
            format,
            renderer: Renderer::new(format == Format::Jsonl),
        }
    }

    /// Writes the records of the chunk `data` to `out`, in place of what was there. The records
    /// that can't be read go to `errors`.
    pub fn chunk(&mut self, data: &[u8], header: &Header, out: &mut Out, errors: &mut Vec<Error>) {
        out.clear();
        self.renderer.start_chunk();
        let live_end = data.len().min(header.free_space as usize);
        let mut nodes = MAX_CHUNK_NODES;
        let mut written = 0;
        let mut at = CHUNK_HEADER;
        while at < live_end {
            let record = match record_at(data, at) {
                Ok(record) => record,
                Err(error) => {
                    let next = find_record(data, header, live_end, at + 1);
                    if next.is_some() || !is_blank(data, at) {
                        errors.push(error);
                    }
                    match next {
                        Some(next) => at = next,
                        None => return,
                    }
                    continue;
                }
            };
            let from = out.len();
            if self.format == Format::Xml {
                out.put(b"Record ");
                text::decimal(out, record.id);
                out.push(b'\n');
            }
            let body = out.len();
            // Few chunks come near these. One that does is made to keep the parser busy.
            let result = if written > MAX_CHUNK_OUTPUT - MAX_OUTPUT || nodes < MAX_NODES {
                fail("a record of a chunk that is too long", at)
            } else {
                self.renderer.record(data, record.start, record.len, out)
            };
            match result {
                Ok(spent) => {
                    nodes -= spent;
                    written += out.len() - body;
                    out.push(b'\n');
                }
                Err(error) => {
                    out.truncate(from);
                    errors.push(error);
                }
            }
            if header.has_ids() && record.id == header.last_id {
                return;
            }
            at = record.end;
        }
        // A chunk that was cut off may end in a record.
        if data.len() < CHUNK
            && at < header.free_space as usize
            && let Err(error) = record_header(data, at)
        {
            errors.push(error);
        }
    }
}
