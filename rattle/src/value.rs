//! Typed values: checking that one is whole, and writing it.

use crate::bytes::{Cursor, Res, array, fail, u16_at, u32_at, u64_at};
use crate::out::Out;
use crate::text::{self, Mode, Time};

pub mod ty {
    //! The types' numbers in the file.
    pub const NULL: u8 = 0x00;
    pub const UTF16: u8 = 0x01;
    pub const ANSI: u8 = 0x02;
    pub const INT8: u8 = 0x03;
    pub const UINT8: u8 = 0x04;
    pub const INT16: u8 = 0x05;
    pub const UINT16: u8 = 0x06;
    pub const INT32: u8 = 0x07;
    pub const UINT32: u8 = 0x08;
    pub const INT64: u8 = 0x09;
    pub const UINT64: u8 = 0x0a;
    pub const REAL32: u8 = 0x0b;
    pub const REAL64: u8 = 0x0c;
    pub const BOOL: u8 = 0x0d;
    pub const BINARY: u8 = 0x0e;
    pub const GUID: u8 = 0x0f;
    pub const SIZE_T: u8 = 0x10;
    pub const FILETIME: u8 = 0x11;
    pub const SYSTIME: u8 = 0x12;
    pub const SID: u8 = 0x13;
    pub const HEX32: u8 = 0x14;
    pub const HEX64: u8 = 0x15;
    pub const HANDLE: u8 = 0x20;
    pub const BINXML: u8 = 0x21;
    pub const EVTXML: u8 = 0x23;
    /// Marks an array of the type in the other bits.
    pub const ARRAY: u8 = 0x80;
    /// Not in a file: a substitution whose elements are built. `off` and `len` are then the
    /// first and the number of them in the tree's list of roots.
    pub const BUILT: u8 = 0x7f;
}

/// A value: its type, and where its bytes are in the chunk. A string runs to its first NUL.
#[derive(Clone, Copy, Debug)]
pub struct Value {
    pub off: u32,
    pub len: u32,
    pub ty: u8,
}

/// The size of a type whose values all have one, or 0.
#[inline(always)]
pub fn width(ty: u8) -> usize {
    match ty {
        ty::INT8 | ty::UINT8 => 1,
        ty::INT16 | ty::UINT16 => 2,
        ty::INT32 | ty::UINT32 | ty::REAL32 | ty::BOOL | ty::HEX32 => 4,
        ty::INT64 | ty::UINT64 | ty::REAL64 | ty::FILETIME | ty::HEX64 => 8,
        ty::GUID | ty::SYSTIME => 16,
        _ => 0,
    }
}

/// Whether `ty` is a type at all.
pub fn known(ty: u8) -> bool {
    ty <= ty::HEX64
        || ty == ty::HANDLE
        || ty == ty::BINXML
        || ty == ty::EVTXML
        || (ty > ty::ARRAY && ty <= ty::ARRAY + ty::HEX64)
}

impl Value {
    pub const NULL: Value = Value {
        off: 0,
        len: 0,
        ty: ty::NULL,
    };

    fn new(ty: u8, start: usize, end: usize) -> Value {
        Value {
            off: start as u32,
            len: (end - start) as u32,
            ty,
        }
    }

    #[inline(always)]
    pub fn bytes<'a>(&self, data: &'a [u8]) -> &'a [u8] {
        &data[self.off as usize..self.off as usize + self.len as usize]
    }

    /// Reads a value of type `ty` at `cursor`, of `size` bytes where that is known.
    pub fn read(cursor: &mut Cursor, ty: u8, size: Option<u16>) -> Res<Value> {
        let start = cursor.at;
        let fixed = width(ty);
        if fixed != 0 {
            cursor.take(fixed)?;
            let mut value = Value::new(ty, start, cursor.at);
            if ty == ty::BOOL && u32_at(cursor.data, start).unwrap_or(0) > 1 {
                // Windows writes bit masks into some of these: any other number is itself.
                value.ty = ty::INT32;
            }
            return Ok(value);
        }
        if ty & ty::ARRAY != 0 {
            let Some(size) = size else {
                return fail("an array with no size", start);
            };
            return Value::read_array(cursor, ty, size as usize);
        }
        match (ty, size) {
            (ty::NULL, _) => Ok(Value::NULL),
            (ty::UTF16, Some(size)) => {
                if size % 2 != 0 {
                    return fail("a UTF-16 string of an odd size", start);
                }
                cursor.take(size as usize)?;
                Ok(Value::new(ty, start, cursor.at))
            }
            (ty::UTF16, None) => {
                let count = cursor.u16()? as usize;
                let start = cursor.take(count * 2)?;
                Ok(Value::new(ty, start, cursor.at))
            }
            (ty::ANSI | ty::BINARY, Some(size)) => {
                cursor.take(size as usize)?;
                Ok(Value::new(ty, start, cursor.at))
            }
            (ty::BINXML, size) => {
                let len = match size {
                    Some(size) => size,
                    None => cursor.u16()?,
                };
                let start = cursor.take(len as usize)?;
                Ok(Value::new(ty, start, cursor.at))
            }
            (ty::SID, _) => {
                read_sid(cursor)?;
                Ok(Value::new(ty, start, cursor.at))
            }
            (ty::SIZE_T, Some(size)) if size == 4 || size == 8 => {
                cursor.take(size as usize)?;
                let ty = if size == 4 { ty::HEX32 } else { ty::HEX64 };
                Ok(Value::new(ty, start, cursor.at))
            }
            _ => fail("a value of an unsupported type", start),
        }
    }

    fn read_array(cursor: &mut Cursor, ty: u8, size: usize) -> Res<Value> {
        let start = cursor.at;
        let item = ty & !ty::ARRAY;
        let fixed = width(item);
        if item == ty::SID {
            while cursor.at - start < size {
                read_sid(cursor)?;
            }
            return Ok(Value::new(ty, start, cursor.at));
        }
        if fixed == 0 && item != ty::UTF16 && item != ty::ANSI {
            return fail("an array of an unsupported type", start);
        }
        if fixed != 0 && size % fixed != 0 {
            return fail("an array of a size that isn't its items'", start);
        }
        cursor.take(size)?;
        let mut value = Value::new(ty, start, cursor.at);
        if item == ty::BOOL {
            let bytes = value.bytes(cursor.data);
            let is_bool = |at: usize| u32_at(bytes, at).unwrap_or(0) <= 1;
            if !(0..size / 4).all(|i| is_bool(i * 4)) {
                value.ty = ty::ARRAY | ty::INT32;
            }
        }
        Ok(value)
    }

    pub fn is_string(&self) -> bool {
        self.ty == ty::UTF16 || self.ty == ty::ANSI
    }

    pub fn is_array(&self) -> bool {
        self.ty & ty::ARRAY != 0
    }

    /// The items of an array, in order.
    pub fn items(&self, data: &[u8]) -> Vec<Value> {
        let mut items = Vec::new();
        let start = self.off as usize;
        let end = start + self.len as usize;
        let item = self.ty & !ty::ARRAY;
        let fixed = width(item);
        let mut at = start;
        match item {
            // Strings that end with a NUL each. A last one without its NUL still counts.
            ty::UTF16 => {
                let end = start + (end - start) / 2 * 2;
                let mut from = start;
                while at < end {
                    if data[at] == 0 && data[at + 1] == 0 {
                        items.push(Value::new(item, from, at));
                        from = at + 2;
                    }
                    at += 2;
                }
                if from < end {
                    items.push(Value::new(item, from, end));
                }
            }
            ty::ANSI => {
                let mut from = start;
                while at < end {
                    if data[at] == 0 {
                        items.push(Value::new(item, from, at));
                        from = at + 1;
                    }
                    at += 1;
                }
                if from < end {
                    items.push(Value::new(item, from, end));
                }
            }
            ty::SID => {
                while at + 8 <= end {
                    let size = 8 + data[at + 1] as usize * 4;
                    items.push(Value::new(item, at, at + size));
                    at += size;
                }
            }
            _ => {
                while at < end {
                    items.push(Value::new(item, at, at + fixed));
                    at += fixed;
                }
            }
        }
        items
    }

    /// Whether an optional substitution leaves the value out.
    #[inline(always)]
    pub fn is_empty(&self, data: &[u8]) -> bool {
        match self.ty {
            ty::NULL => true,
            ty::UTF16 => self.len < 2 || u16_at(data, self.off as usize) == Some(0),
            // Its NULs aren't part of it.
            ty::ANSI => self.bytes(data).iter().all(|&byte| byte == 0),
            ty::BINARY | ty::BINXML => self.len == 0,
            _ if self.is_array() => self.is_empty_array(),
            _ => false,
        }
    }

    pub fn is_empty_array(&self) -> bool {
        match self.ty & !ty::ARRAY {
            // An odd last byte is no unit.
            ty::UTF16 => self.len < 2,
            _ => self.len == 0,
        }
    }

    /// Whether JSON writes the value without quotes.
    #[inline(always)]
    pub fn is_bare(&self) -> bool {
        (self.ty >= ty::INT8 && self.ty <= ty::UINT64) || self.ty == ty::BOOL
    }

    /// Writes the value's text. An array's items have commas between them.
    #[inline(always)]
    pub fn write(&self, data: &[u8], out: &mut Out, mode: Mode) {
        if self.ty == ty::UTF16 {
            text::utf16(out, data, self.off as usize, self.len as usize, mode);
        } else {
            self.write_other(data, out, mode);
        }
    }

    #[inline(never)]
    fn write_other(&self, data: &[u8], out: &mut Out, mode: Mode) {
        let at = self.off as usize;
        let half = |at| u16_at(data, at).unwrap_or(0);
        let word = |at| u32_at(data, at).unwrap_or(0);
        let long = |at| u64_at(data, at).unwrap_or(0);
        match self.ty {
            ty::UTF16 => text::utf16(out, data, at, self.len as usize, mode),
            ty::ANSI => text::ansi(out, self.bytes(data), mode),
            ty::INT8 => text::signed(out, data[at] as i8 as i64),
            ty::UINT8 => text::decimal(out, data[at] as u64),
            ty::INT16 => text::signed(out, half(at) as i16 as i64),
            ty::UINT16 => text::decimal(out, half(at) as u64),
            ty::INT32 => text::signed(out, word(at) as i32 as i64),
            ty::UINT32 => text::decimal(out, word(at) as u64),
            ty::INT64 => text::signed(out, long(at) as i64),
            ty::UINT64 => text::decimal(out, long(at)),
            ty::REAL32 => text::float32(out, f32::from_bits(word(at))),
            ty::REAL64 => text::float64(out, f64::from_bits(long(at))),
            ty::BOOL => match word(at) {
                0 => out.put(b"false"),
                1 => out.put(b"true"),
                other => text::signed(out, other as i32 as i64),
            },
            ty::BINARY => text::binary(out, self.bytes(data)),
            ty::GUID => text::guid(out, &array::<16>(data, at).unwrap_or([0; 16])),
            ty::FILETIME => Time::of_filetime(long(at)).write(out),
            ty::SYSTIME => {
                let bytes = array::<16>(data, at).unwrap_or([0; 16]);
                Time::of_systemtime(&bytes).write(out);
            }
            ty::SID => write_sid(out, self.bytes(data)),
            ty::HEX32 => text::hexadecimal(out, word(at) as u64),
            ty::HEX64 => text::hexadecimal(out, long(at)),
            ty::SIZE_T if self.len == 4 => text::hexadecimal(out, word(at) as u64),
            ty::SIZE_T => text::hexadecimal(out, long(at)),
            _ if self.is_array() => {
                let mut first = true;
                for item in self.items(data) {
                    if !first {
                        out.push(b',');
                    }
                    first = false;
                    item.write_other(data, out, mode);
                }
            }
            // NULL, and an embedded document with no bytes.
            _ => {}
        }
    }

    /// Whether two strings have the same bytes.
    pub fn same_text(&self, other: &Value, data: &[u8]) -> bool {
        self.ty == other.ty && self.bytes(data) == other.bytes(data)
    }
}

fn read_sid(cursor: &mut Cursor) -> Res<()> {
    let Some(head) = array::<8>(cursor.data, cursor.at) else {
        return fail("a truncated SID", cursor.at);
    };
    cursor.take(8 + head[1] as usize * 4)?;
    Ok(())
}

fn write_sid(out: &mut Out, sid: &[u8]) {
    let Some(head) = sid.first_chunk::<8>() else {
        out.put(b"S-?");
        return;
    };
    let mut authority = 0u64;
    for &byte in &head[2..] {
        authority = authority << 8 | byte as u64;
    }
    out.put(b"S-");
    text::decimal(out, head[0] as u64);
    out.push(b'-');
    text::decimal(out, authority);
    let mut at = 8;
    while let Some(part) = u32_at(sid, at) {
        out.push(b'-');
        text::decimal(out, part as u64);
        at += 4;
    }
}
