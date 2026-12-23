//! The file's header, and the order that its chunks are read in.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use crate::bytes::{Res, crc32, u16_at, u32_at};
use crate::chunk::{CHUNK, CHUNK_HEADER, Header};

const FILE_HEADER: usize = 4096;

/// Why nothing can be read, or why the rest can't.
pub enum Fatal {
    Io(io::Error),
    Header(&'static str),
}

impl From<io::Error> for Fatal {
    fn from(error: io::Error) -> Fatal {
        Fatal::Io(error)
    }
}

/// Reads as much of `buffer` as the file has at `offset`.
fn read_at(file: &mut File, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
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

fn chunk_offset(number: u64) -> u64 {
    FILE_HEADER as u64 + number * CHUNK as u64
}

/// The number of the chunk with the oldest records, where Windows starts to read a log.
fn oldest_chunk(file: &mut File, count: u64) -> io::Result<u64> {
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

/// A chunk that was read into a buffer.
pub struct Chunk {
    pub number: u64,
    pub len: usize,
    /// Its header, or why it has none.
    pub header: Res<Header>,
}

/// A log's chunks, from the one with the oldest records on. The first ones come last.
pub struct Log {
    file: File,
    /// How many whole chunks there are.
    count: u64,
    oldest: u64,
    /// The number of the next chunk.
    number: u64,
    has_wrapped: bool,
}

impl Log {
    pub fn new(mut file: File) -> Result<Log, Fatal> {
        let mut header = vec![0; FILE_HEADER];
        if read_at(&mut file, 0, &mut header)? < FILE_HEADER {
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
        let oldest = oldest_chunk(&mut file, count)?;
        Ok(Log {
            file,
            count,
            oldest,
            number: oldest,
            has_wrapped: false,
        })
    }

    /// Reads the next chunk that has been used into `buffer`, if there is one.
    pub fn next_chunk(&mut self, buffer: &mut [u8]) -> io::Result<Option<Chunk>> {
        loop {
            if self.has_wrapped && self.number >= self.oldest {
                return Ok(None);
            }
            let number = self.number;
            let len = read_at(&mut self.file, chunk_offset(number), buffer)?;
            let header = Header::read(&buffer[..len]);
            if header.is_err() && number >= self.count {
                // The end, or what is left of the oldest chunk's log before it.
                if self.has_wrapped {
                    return Ok(None);
                }
                self.has_wrapped = true;
                self.number = 0;
                continue;
            }
            self.number += 1;
            if header.is_ok() || buffer[..len].iter().any(|&byte| byte != 0) {
                return Ok(Some(Chunk {
                    number,
                    len,
                    header,
                }));
            }
        }
    }
}
