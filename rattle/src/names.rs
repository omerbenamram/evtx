//! The names of elements and attributes.

use crate::bytes::{Res, fail, u16_at};
use crate::out::{Out, Span};
use crate::text::{self, Mode};

/// A name's number. Equal names have equal numbers, in every chunk of the file.
pub type NameId = u32;

pub const EVENT: NameId = 0;
pub const EVENT_DATA: NameId = 1;
pub const USER_DATA: NameId = 2;
pub const DATA: NameId = 3;
pub const NAME: NameId = 4;
const FIRST: [&[u8]; 5] = [b"Event", b"EventData", b"UserData", b"Data", b"Name"];

/// Every name seen, and where the current chunk has each.
pub struct Names {
    text: Vec<u8>,
    spans: Vec<Span>,
    /// An open-addressed table of numbers plus one, whose size is a power of two.
    table: Vec<u32>,
    /// The number plus one of the name at each offset of the chunk that was read.
    at_offset: Vec<u32>,
    /// The offsets that `at_offset` has a number for.
    offsets: Vec<u32>,
    /// The text of the name that is being read.
    scratch: Out,
}

/// Where a name's length is, after a link and a hash.
const LINK: usize = 6;

impl Names {
    pub fn new() -> Names {
        let mut names = Names {
            text: Vec::new(),
            spans: Vec::new(),
            table: vec![0; 256],
            at_offset: vec![0; 0x10000],
            offsets: Vec::new(),
            scratch: Out::with_capacity(256),
        };
        for name in FIRST {
            names.intern(name);
        }
        names
    }

    /// Forgets where the last chunk had its names.
    pub fn start_chunk(&mut self) {
        for &offset in &self.offsets {
            self.at_offset[offset as usize] = 0;
        }
        self.offsets.clear();
    }

    #[inline(always)]
    pub fn text(&self, name: NameId) -> &[u8] {
        self.spans[name as usize].of(&self.text)
    }

    pub fn intern(&mut self, name: &[u8]) -> NameId {
        let mask = self.table.len() - 1;
        let mut slot = hash(name) as usize & mask;
        loop {
            let entry = self.table[slot];
            if entry == 0 {
                break;
            }
            if self.text(entry - 1) == name {
                return entry - 1;
            }
            slot = (slot + 1) & mask;
        }
        let id = self.spans.len() as u32;
        let start = self.text.len();
        self.text.extend_from_slice(name);
        self.spans.push(Span::new(start, self.text.len()));
        self.table[slot] = id + 1;
        if self.spans.len() * 2 > self.table.len() {
            self.grow();
        }
        id
    }

    fn grow(&mut self) {
        let size = self.table.len() * 2;
        self.table.clear();
        self.table.resize(size, 0);
        for id in 0..self.spans.len() {
            let mut slot = hash(self.text(id as u32)) as usize & (size - 1);
            while self.table[slot] != 0 {
                slot = (slot + 1) & (size - 1);
            }
            self.table[slot] = id as u32 + 1;
        }
    }

    /// The name at `offset` of the chunk's `data`.
    #[inline(always)]
    pub fn at(&mut self, data: &[u8], offset: u32) -> Res<NameId> {
        if let Some(&entry) = self.at_offset.get(offset as usize)
            && entry != 0
        {
            return Ok(entry - 1);
        }
        self.read(data, offset)
    }

    #[inline(never)]
    fn read(&mut self, data: &[u8], offset: u32) -> Res<NameId> {
        let at = offset as usize + LINK;
        let Some(count) = u16_at(data, at) else {
            return fail("a truncated name", at);
        };
        let start = at + 2;
        let end = start + count as usize * 2;
        if u16_at(data, end).is_none() {
            return fail("a truncated name", at);
        }
        self.scratch.clear();
        if !read_name(&data[start..end], &mut self.scratch) {
            return fail("a name that isn't an XML name in UTF-16", at);
        }
        let name = std::mem::replace(&mut self.scratch, Out::with_capacity(0));
        let id = self.intern(name.bytes());
        self.scratch = name;
        if let Some(entry) = self.at_offset.get_mut(offset as usize) {
            *entry = id + 1;
            self.offsets.push(offset);
        }
        Ok(id)
    }
}

/// FNV-1a.
pub fn hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in bytes {
        hash = (hash ^ byte as u64).wrapping_mul(0x100_0000_01b3);
    }
    // The low bits, which index the tables, depend on the high ones as well.
    hash ^ hash >> 32
}

/// Writes the name in `raw`, which ends at its first NUL. Gives whether it is a `Name` of XML 1.0
/// (fifth edition), productions 4, 4a and 5.
fn read_name(raw: &[u8], out: &mut Out) -> bool {
    let mut at = 0;
    while let Some(unit) = u16_at(raw, at) {
        at += 2;
        let mut code = unit as u32;
        match unit {
            0 => break,
            0xd800..=0xdbff => {
                let low = u16_at(raw, at).unwrap_or(0) as u32;
                at += 2;
                if low < 0xdc00 || low > 0xdfff {
                    return false;
                }
                code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
            }
            _ => {}
        }
        if !starts_name(code) && (out.len() == 0 || !continues_name(code)) {
            return false;
        }
        text::one_character(out, code, Mode::Raw);
    }
    out.len() != 0
}

fn starts_name(code: u32) -> bool {
    matches!(code,
        0x3a | 0x41..=0x5a | 0x5f | 0x61..=0x7a
        | 0xc0..=0xd6 | 0xd8..=0xf6 | 0xf8..=0x2ff
        | 0x370..=0x37d | 0x37f..=0x1fff | 0x200c..=0x200d
        | 0x2070..=0x218f | 0x2c00..=0x2fef | 0x3001..=0xd7ff
        | 0xf900..=0xfdcf | 0xfdf0..=0xfffd | 0x10000..=0xeffff)
}

/// Whether a character that can't start a name can go on with one.
fn continues_name(code: u32) -> bool {
    matches!(code, 0x2d | 0x2e | 0x30..=0x39 | 0xb7 | 0x300..=0x36f | 0x203f..=0x2040)
}
