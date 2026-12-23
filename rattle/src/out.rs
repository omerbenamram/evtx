//! The output buffer.

/// Bytes written so far. `buf` is all initialized, so that a write is one bounds check and a
/// copy of a constant size, and `len <= buf.len()` always holds.
pub struct Out {
    buf: Vec<u8>,
    len: usize,
}

/// A range of a program's literal bytes, or of any other list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    pub const EMPTY: Span = Span { start: 0, end: 0 };

    pub fn new(start: usize, end: usize) -> Span {
        Span {
            start: start as u32,
            end: end as u32,
        }
    }

    #[inline(always)]
    pub fn of<T>(self, items: &[T]) -> &[T] {
        &items[self.start as usize..self.end as usize]
    }

    #[inline(always)]
    pub fn is_empty(self) -> bool {
        self.start == self.end
    }
}

/// The size of the copy that writes a short run of bytes.
const SHORT: usize = 32;

impl Out {
    pub fn with_capacity(capacity: usize) -> Out {
        Out {
            buf: vec![0; capacity],
            len: 0,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline(always)]
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    #[inline(always)]
    pub fn truncate(&mut self, len: usize) {
        if len < self.len {
            self.len = len;
        }
    }

    #[inline(always)]
    pub fn last(&self) -> Option<u8> {
        if self.len == 0 {
            return None;
        }
        self.buf.get(self.len - 1).copied()
    }

    /// At least `more` bytes to write to. `advance` then says how many were.
    #[inline(always)]
    pub fn room(&mut self, more: usize) -> &mut [u8] {
        if self.buf.len() - self.len < more {
            self.grow(more);
        }
        &mut self.buf[self.len..]
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, more: usize) {
        let size = (self.buf.len() * 2).max(self.len + more).max(256);
        self.buf.resize(size, 0);
    }

    /// Keeps the next `written` bytes, which must fit what `room` gave.
    #[inline(always)]
    pub fn advance(&mut self, written: usize) {
        let len = self.len + written;
        assert!(len <= self.buf.len());
        self.len = len;
    }

    #[inline(always)]
    pub fn push(&mut self, byte: u8) {
        if self.len >= self.buf.len() {
            self.grow(1);
        }
        self.buf[self.len] = byte;
        self.len += 1;
    }

    #[inline(always)]
    pub fn put(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        self.room(len)[..len].copy_from_slice(bytes);
        self.len += len;
    }

    /// Writes the lowest `len` bytes of `word`, of which there are at most 8.
    #[inline(always)]
    pub fn put_word(&mut self, word: u64, len: usize) {
        if let Some(to) = self.room(8).first_chunk_mut::<8>() {
            *to = word.to_le_bytes();
        }
        self.advance(len);
    }

    /// Writes `span` of `bytes`. A short one is written with a copy of a constant size where
    /// both sides have the bytes for it, and what is past its end is written over later.
    #[inline(always)]
    pub fn put_span(&mut self, bytes: &[u8], span: Span) {
        let len = (span.end - span.start) as usize;
        if len <= SHORT
            && let Some(rest) = bytes.get(span.start as usize..)
            && let Some(from) = rest.first_chunk::<SHORT>()
            && let Some(to) = self.room(SHORT).first_chunk_mut::<SHORT>()
        {
            *to = *from;
            self.len += len;
        } else {
            self.put(span.of(bytes));
        }
    }

    pub fn spaces(&mut self, count: usize) {
        for _ in 0..count {
            self.push(b' ');
        }
    }

    /// Writes again what was written from `start` to `end`.
    #[inline(always)]
    pub fn repeat(&mut self, start: usize, end: usize) {
        let len = end - start;
        if self.buf.len() - self.len < len {
            self.grow(len);
        }
        self.buf.copy_within(start..end, self.len);
        self.len += len;
    }

    /// Takes back what was written from `start` on.
    pub fn split_off(&mut self, start: usize) -> Vec<u8> {
        let tail = self.buf[start..self.len].to_vec();
        self.len = start;
        tail
    }

    pub fn into_vec(mut self) -> Vec<u8> {
        self.buf.truncate(self.len);
        self.buf.shrink_to_fit();
        self.buf
    }
}
