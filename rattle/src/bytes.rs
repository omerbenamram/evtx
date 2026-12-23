//! Reading little-endian fields, and the one error type.

/// Why something in the file can't be read, and where in the chunk or the file that is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error {
    pub what: &'static str,
    pub at: usize,
}

pub type Res<T> = Result<T, Error>;

#[cold]
pub fn fail<T>(what: &'static str, at: usize) -> Res<T> {
    Err(Error { what, at })
}

/// An error about a record's structure rather than a place in it.
#[cold]
pub fn model<T>(what: &'static str) -> Res<T> {
    Err(Error { what, at: 0 })
}

#[inline(always)]
pub fn array<const N: usize>(data: &[u8], at: usize) -> Option<[u8; N]> {
    data.get(at..)?.first_chunk::<N>().copied()
}

#[inline(always)]
pub fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    array::<2>(data, at).map(u16::from_le_bytes)
}

#[inline(always)]
pub fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    array::<4>(data, at).map(u32::from_le_bytes)
}

#[inline(always)]
pub fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    array::<8>(data, at).map(u64::from_le_bytes)
}

/// A position in some bytes. Every read is checked and moves it.
#[derive(Clone, Copy)]
pub struct Cursor<'a> {
    pub data: &'a [u8],
    pub at: usize,
}

impl<'a> Cursor<'a> {
    pub fn new(data: &'a [u8], at: usize) -> Res<Cursor<'a>> {
        let mut cursor = Cursor { data, at: 0 };
        cursor.go(at)?;
        Ok(cursor)
    }

    /// Moves to `at`, which may be the end.
    #[inline(always)]
    pub fn go(&mut self, at: usize) -> Res<()> {
        if at > self.data.len() {
            return fail("position past the end", at);
        }
        self.at = at;
        Ok(())
    }

    #[inline(always)]
    pub fn u8(&mut self) -> Res<u8> {
        match self.data.get(self.at) {
            Some(byte) => {
                self.at += 1;
                Ok(*byte)
            }
            None => fail("truncated", self.at),
        }
    }

    #[inline(always)]
    pub fn u16(&mut self) -> Res<u16> {
        match u16_at(self.data, self.at) {
            Some(value) => {
                self.at += 2;
                Ok(value)
            }
            None => fail("truncated", self.at),
        }
    }

    #[inline(always)]
    pub fn u32(&mut self) -> Res<u32> {
        match u32_at(self.data, self.at) {
            Some(value) => {
                self.at += 4;
                Ok(value)
            }
            None => fail("truncated", self.at),
        }
    }

    /// Moves past `len` bytes and gives where they start.
    #[inline(always)]
    pub fn take(&mut self, len: usize) -> Res<usize> {
        let start = self.at;
        if self.data.len() - start < len {
            return fail("truncated", start);
        }
        self.at = start + len;
        Ok(start)
    }
}

/// CRC-32 (IEEE) of `data`, a bit at a time: only the file header's 120 bytes need it.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                crc >> 1 ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
