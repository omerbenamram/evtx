//! The file's header, its chunks and their records.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::bytes::{Error, Res, array, crc32, fail, u16_at, u32_at, u64_at};
use crate::exec::Renderer;
use crate::out::Out;
use crate::text;
use crate::tree::MAX_NODES;

const CHUNK: usize = 0x10000;
const FILE_HEADER: usize = 4096;
const CHUNK_HEADER: usize = 512;
const RECORD_HEADER: usize = 24;
/// A record's header, and the copy of its size at its end.
const SMALLEST_RECORD: usize = RECORD_HEADER + 4;

/// What the records of one chunk may be written as, and be built from, in all.
const MAX_CHUNK_OUTPUT: usize = 4 * crate::program::MAX_OUTPUT;
const MAX_CHUNK_NODES: usize = 4 * MAX_NODES;

/// What couldn't be read.
#[derive(Default)]
pub struct Missing {
    pub records: usize,
    pub chunks: usize,
}

/// How the records are written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// Indented, each after a line with its number.
    Xml,
    /// One to a line.
    Jsonl,
}

/// Reads as much of `buffer` as the file has at `offset`.
fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
    file.seek(SeekFrom::Start(offset))?;
    let mut len = 0;
    while len < buffer.len() {
        let read = file.read(&mut buffer[len..])?;
        if read == 0 {
            break;
        }
        len += read;
    }
    Ok(len)
}

/// Why nothing can be read.
pub enum Fatal {
    Io(std::io::Error),
    Header(&'static str),
}

impl From<std::io::Error> for Fatal {
    fn from(error: std::io::Error) -> Fatal {
        Fatal::Io(error)
    }
}

/// A chunk's header.
#[derive(Clone, Copy)]
struct Header {
    first_id: u64,
    last_id: u64,
    last_record: u32,
    free_space: u32,
}

impl Header {
    fn read(chunk: &[u8]) -> Res<Header> {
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

    fn has_ids(&self) -> bool {
        self.first_id <= self.last_id
    }
}

/// The number of the chunk with the oldest records, where Windows starts to read a log.
fn oldest_chunk(file: &mut File, count: u64) -> std::io::Result<u64> {
    let mut header = [0; CHUNK_HEADER];
    let mut oldest = 0;
    let mut lowest = u64::MAX;
    for number in 0..=count {
        if read_at(file, chunk_offset(number), &mut header)? < CHUNK_HEADER {
            break;
        }
        if let Ok(header) = Header::read(&header)
            && header.has_ids()
            && header.first_id < lowest
        {
            lowest = header.first_id;
            oldest = number;
        }
    }
    Ok(oldest)
}

fn chunk_offset(number: u64) -> u64 {
    FILE_HEADER as u64 + number * CHUNK as u64
}

/// Writes all the records of `file` to `to`.
pub fn dump(file: &mut File, format: Format, to: &mut impl Write) -> Result<Missing, Fatal> {
    let mut header = vec![0; FILE_HEADER];
    if read_at(file, 0, &mut header)? < FILE_HEADER {
        return Err(Fatal::Header("the file ends in its header"));
    }
    if !header.starts_with(b"ElfFile\0") {
        return Err(Fatal::Header("this is not an EVTX file"));
    }
    let stored = u32_at(&header, 124).unwrap_or(0);
    let computed = crc32(&header[..120]);
    if u32_at(&header, 120).unwrap_or(0) & 4 == 0 && stored != computed {
        eprintln!(
            "warning: the file header's CRC32 is invalid (stored {stored:#010x}, computed \
             {computed:#010x}); reading the file anyway"
        );
    }
    let first = u16_at(&header, 40).unwrap_or(0) as u64;
    let len = file.seek(SeekFrom::End(0))?;
    if len < first {
        return Err(Fatal::Header("the file ends before its first chunk"));
    }
    let count = (len - first) / CHUNK as u64;

    let mut dump = Dump {
        format,
        renderer: Renderer::new(format == Format::Jsonl),
        out: Out::with_capacity(8 * CHUNK),
        missing: Missing::default(),
    };
    let mut chunk = vec![0; CHUNK];
    let oldest = oldest_chunk(file, count)?;
    for (from, to_chunk) in [(oldest, u64::MAX), (0, oldest)] {
        let mut number = from;
        while number < to_chunk {
            let len = read_at(file, chunk_offset(number), &mut chunk)?;
            let data = &chunk[..len];
            match Header::read(data) {
                Ok(header) => {
                    dump.chunk(data, &header);
                    to.write_all(dump.out.bytes())?;
                }
                Err(_) if number >= count => break,
                Err(_) if data.iter().all(|&byte| byte == 0) => {}
                Err(error) => {
                    eprintln!("Error: chunk {number}: {}", error.what);
                    dump.missing.chunks += 1;
                }
            }
            number += 1;
        }
    }
    Ok(dump.missing)
}

struct Dump {
    format: Format,
    renderer: Renderer,
    out: Out,
    missing: Missing,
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

impl Dump {
    /// Writes the records of a chunk to `out`, in place of the last one's.
    fn chunk(&mut self, data: &[u8], header: &Header) {
        self.out.clear();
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
                        self.fail(&error);
                    }
                    match next {
                        Some(next) => at = next,
                        None => return,
                    }
                    continue;
                }
            };
            let from = self.out.len();
            if self.format == Format::Xml {
                self.out.put(b"Record ");
                text::decimal(&mut self.out, record.id);
                self.out.push(b'\n');
            }
            let body = self.out.len();
            // Few chunks come near these. One that does is made to keep the parser busy.
            let result = if written > MAX_CHUNK_OUTPUT - crate::program::MAX_OUTPUT
                || nodes < MAX_NODES
            {
                fail("a record of a chunk that is too long", at)
            } else {
                let out = &mut self.out;
                self.renderer.record(data, record.start, record.len, out)
            };
            match result {
                Ok(spent) => {
                    nodes -= spent;
                    written += self.out.len() - body;
                    self.out.push(b'\n');
                }
                Err(error) => {
                    self.out.truncate(from);
                    self.fail(&error);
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
            self.fail(&error);
        }
    }

    fn fail(&mut self, error: &Error) {
        eprintln!("Error: at {:#x}: {}", error.at, error.what);
        self.missing.records += 1;
    }
}
