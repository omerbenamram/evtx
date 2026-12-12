//! Renders the UTF-16 strings that repeat within a chunk from a copy of their text.
//!
//! A log repeats many of its strings record after record, often paths and names, and each one
//! costs a UTF-16 conversion and an escaping scan. A [`TextCache`] keeps the text of the last
//! few strings it wrote, so a repeat costs one comparison and one copy. Its key is the string's
//! whole raw value and the escape mode, compared byte for byte, and its text is what the
//! formatter wrote for exactly that key, so a hit writes what a miss would.
//!
//! The cache lives in the chunk's preflight scratch and its keys borrow the chunk, so it never
//! outlives the chunk.

use std::cell::{Cell, RefCell};

use crate::binxml::value_render::{StringEscapeMode, ValueRenderer};
use crate::err::Result;
use crate::utils::Utf16LeSlice;

/// Entries in the table. A string uses the entry of its length in code units, modulo this.
/// Smaller tables hit less often on real logs, and 16 entries take under 2 KiB.
const ENTRIES: usize = 16;

/// Most bytes of text an entry keeps: most repeated paths and names fit. A longer text is
/// written and not kept.
const MAX_TEXT: usize = 96;

/// Longest raw value the cache looks up: 96 code units, whose text fits an entry when it is
/// ASCII that needs no escaping. A longer value seldom fits, so it skips the lookup.
const MAX_RAW: usize = 2 * MAX_TEXT;

/// Stop looking up strings for the rest of this chunk after a table's worth of misses
/// in a row. This avoids copying every distinct string in a log, at the cost of missing
/// later repeats if the first values in a chunk are all different.
const MAX_MISSES: u8 = 16;

const _: () = assert!(MAX_TEXT <= u8::MAX as usize);

struct Entry<'a> {
    raw: &'a [u8],
    mode: StringEscapeMode,
    len: u8,
    text: [u8; MAX_TEXT],
}

impl Default for Entry<'_> {
    /// Matches no lookup: an empty value is never looked up.
    fn default() -> Self {
        Entry {
            raw: &[],
            mode: StringEscapeMode::Plain,
            len: 0,
            text: [0; MAX_TEXT],
        }
    }
}

/// The text of a chunk's recent UTF-16 strings (see the module docs).
#[derive(Default)]
pub(super) struct TextCache<'a> {
    /// Empty until the first lookup, then `ENTRIES` long. On the heap: an entry is 120 bytes.
    entries: RefCell<Vec<Entry<'a>>>,
    /// Misses since the last hit, up to `MAX_MISSES`.
    misses: Cell<u8>,
}

impl<'a> TextCache<'a> {
    /// Writes the text of the UTF-16 value `bytes` in `mode`, as
    /// `write_utf16_escaped(out, Utf16LeSlice::until_nul(bytes), mode)` does.
    #[inline(always)]
    pub(super) fn write(
        &self,
        bytes: &'a [u8],
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
        mode: StringEscapeMode,
    ) -> Result<()> {
        let misses = self.misses.get();
        if misses >= MAX_MISSES || bytes.len() > MAX_RAW {
            return vr.write_utf16_escaped(out, Utf16LeSlice::until_nul(bytes), mode);
        }
        let mut entries = self.entries.borrow_mut();
        if entries.is_empty() {
            entries.resize_with(ENTRIES, Entry::default);
        }
        let entry = &mut entries[bytes.len() / 2 % ENTRIES];
        if entry.mode == mode && entry.raw == bytes {
            self.misses.set(0);
            out.extend_from_slice(&entry.text[..usize::from(entry.len)]);
            return Ok(());
        }
        self.misses.set(misses + 1);
        let from = out.len();
        vr.write_utf16_escaped(out, Utf16LeSlice::until_nul(bytes), mode)?;
        // A text that doesn't fit leaves the entry's previous key and text, which still match.
        let text = &out[from..];
        if text.len() <= MAX_TEXT {
            entry.raw = bytes;
            entry.mode = mode;
            entry.len = text.len() as u8;
            entry.text[..text.len()].copy_from_slice(text);
        }
        Ok(())
    }

    /// Misses since the last hit.
    #[cfg(test)]
    pub(super) fn misses(&self) -> u8 {
        self.misses.get()
    }
}

#[cfg(test)]
pub(super) fn utf16_str(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the formatter writes for `bytes`.
    fn expected(bytes: &[u8], mode: StringEscapeMode) -> Vec<u8> {
        let mut out = Vec::new();
        ValueRenderer::new()
            .write_utf16_escaped(&mut out, Utf16LeSlice::until_nul(bytes), mode)
            .unwrap();
        out
    }

    /// Writes `bytes` through `cache` after some earlier output, and checks it against the
    /// formatter. The tests tell a hit by `misses` going to 0.
    fn write<'a>(cache: &TextCache<'a>, bytes: &'a [u8], mode: StringEscapeMode) {
        let mut out = b"earlier".to_vec();
        cache
            .write(bytes, &mut ValueRenderer::new(), &mut out, mode)
            .unwrap();
        assert_eq!(&out[..7], b"earlier");
        assert_eq!(&out[7..], expected(bytes, mode), "{mode:?} {bytes:?}");
    }

    fn texts(cache: &TextCache<'_>) -> Vec<Vec<u8>> {
        let entries = cache.entries.borrow();
        let kept = entries.iter().filter(|e| !e.raw.is_empty());
        kept.map(|e| e.text[..usize::from(e.len)].to_vec())
            .collect()
    }

    #[test]
    fn repeats_write_the_formatter_text_and_hit() {
        let mut samples = vec![
            utf16_str("C:\\Windows\\System32\\svchost.exe"),
            utf16_str("<a href=\"x\">'b' & c</a>"),
            utf16_str("tab\tnew\nline\r\u{1}\u{1f}\u{7f}ctl"),
            utf16_str("Ünïcødé ñame ü"),
            utf16_str("emoji 😀 pair 𝄞!"),
            utf16_str("embedded\0after the NUL"),
            utf16_str("\0nothing before the NUL"),
        ];
        // Lone surrogates, high then low, and a reversed pair.
        samples.push(
            [0x61, 0xD800, 0x62, 0xDC00, 0x63, 0xDC00, 0xD800, 0x64, 0x65]
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect(),
        );
        for mode in StringEscapeMode::ALL {
            for bytes in &samples {
                let cache = TextCache::default();
                write(&cache, bytes, mode);
                assert_eq!(cache.misses(), 1);
                write(&cache, bytes, mode);
                assert_eq!(cache.misses(), 0, "{mode:?} {bytes:?} hit");
                write(&cache, bytes, mode);
                assert_eq!(cache.misses(), 0);
            }
        }
    }

    #[test]
    fn same_length_and_colliding_values_never_share_text() {
        let a = utf16_str("abcdefghijklmnopq");
        let last = a.len() - 1;
        let mut b = a.clone();
        b[last - 1] ^= 1; // the low byte of the last unit
        let mut c = a.clone();
        c[last] = 1; // its high byte
        let d = utf16_str("abcdefghijklmnopqrstuvwxyz0123456"); // 33 units: same entry as 17
        for mode in StringEscapeMode::ALL {
            let cache = TextCache::default();
            for bytes in [&a, &b, &c, &d, &a] {
                write(&cache, bytes, mode);
            }
            assert_eq!(cache.misses(), 5, "every one replaced the entry");
            write(&cache, &a, mode);
            assert_eq!(cache.misses(), 0);
        }
    }

    #[test]
    fn modes_are_part_of_the_key() {
        let bytes = utf16_str("\"quoted\" 'single' <tag> & \\");
        let cache = TextCache::default();
        for mode in StringEscapeMode::ALL
            .into_iter()
            .chain(StringEscapeMode::ALL)
        {
            write(&cache, &bytes, mode);
        }
        assert_eq!(cache.misses(), 8);
        let outputs: Vec<_> = StringEscapeMode::ALL
            .iter()
            .map(|&m| expected(&bytes, m))
            .collect();
        for (i, a) in outputs.iter().enumerate() {
            for b in &outputs[i + 1..] {
                assert_ne!(a, b, "each mode writes a different text");
            }
        }
    }

    #[test]
    fn length_bounds() {
        let at_max = utf16_str(&"x".repeat(MAX_RAW / 2));
        let past_max = utf16_str(&"x".repeat(MAX_RAW / 2 + 1));
        let short = utf16_str("abcdefgh");
        for mode in StringEscapeMode::ALL {
            let cache = TextCache::default();
            // The longest value it looks up fits.
            write(&cache, &at_max, mode);
            write(&cache, &at_max, mode);
            assert_eq!(cache.misses(), 0);
            assert_eq!(texts(&cache), [expected(&at_max, mode)]);
            // One unit more skips the cache and keeps the count.
            write(&cache, &short, mode);
            assert_eq!(cache.misses(), 1);
            write(&cache, &past_max, mode);
            write(&cache, &past_max, mode);
            assert_eq!(cache.misses(), 1);
            assert_eq!(texts(&cache).len(), 2);
        }
    }

    #[test]
    fn text_too_long_to_keep_leaves_the_previous_pair() {
        // 32 and 48 units: the same entry. The second's UTF-8 is 144 bytes.
        let kept = utf16_str(&"k".repeat(32));
        let long = utf16_str(&"中".repeat(48));
        for mode in StringEscapeMode::ALL {
            assert!(expected(&long, mode).len() > MAX_TEXT);
            let cache = TextCache::default();
            write(&cache, &kept, mode);
            write(&cache, &long, mode);
            write(&cache, &long, mode);
            assert_eq!(cache.misses(), 3);
            write(&cache, &kept, mode);
            assert_eq!(cache.misses(), 0, "the earlier pair still hits");
            assert_eq!(texts(&cache), [expected(&kept, mode)]);
        }
        // A text of exactly `MAX_TEXT` bytes is kept, and one more byte isn't.
        let fits = utf16_str(&format!("{}&", "a".repeat(MAX_TEXT - 5)));
        let over = utf16_str(&format!("{}&", "a".repeat(MAX_TEXT - 4)));
        let xml = StringEscapeMode::Xml {
            in_attribute: false,
        };
        assert_eq!(expected(&fits, xml).len(), MAX_TEXT);
        let cache = TextCache::default();
        write(&cache, &fits, xml);
        write(&cache, &fits, xml);
        assert_eq!(cache.misses(), 0);
        write(&cache, &over, xml);
        write(&cache, &over, xml);
        assert_eq!(cache.misses(), 2);
    }

    #[test]
    fn turns_off_after_consecutive_misses() {
        let values: Vec<_> = (0..=MAX_MISSES)
            .map(|i| utf16_str(&format!("distinct value number {i:02}")))
            .collect();
        let mode = StringEscapeMode::Json;
        let cache = TextCache::default();
        // A hit before the limit starts the count over.
        for bytes in &values[..usize::from(MAX_MISSES) - 1] {
            write(&cache, bytes, mode);
        }
        assert_eq!(cache.misses(), MAX_MISSES - 1);
        write(&cache, &values[usize::from(MAX_MISSES) - 2], mode);
        assert_eq!(cache.misses(), 0);
        // All the values share an entry. `MAX_MISSES` in a row turn the cache off: the stored
        // value no longer hits, and another isn't stored.
        for bytes in &values[1..] {
            write(&cache, bytes, mode);
        }
        assert_eq!(cache.misses(), MAX_MISSES);
        let before = texts(&cache);
        assert_eq!(before, [expected(values.last().unwrap(), mode)]);
        for bytes in [values.last().unwrap(), &values[0]] {
            write(&cache, bytes, mode);
        }
        assert_eq!(cache.misses(), MAX_MISSES);
        assert_eq!(texts(&cache), before);
    }

    #[test]
    fn each_chunk_starts_empty() {
        // One chunk's cache, full and turned off, and the next chunk's, with equal values.
        let first: Vec<_> = (0..=MAX_MISSES)
            .map(|i| utf16_str(&format!("first chunk value {i:02}")))
            .collect();
        let second = first.clone();
        let mode = StringEscapeMode::Xml { in_attribute: true };
        let old = TextCache::default();
        for bytes in &first {
            write(&old, bytes, mode);
        }
        assert_eq!(old.misses(), MAX_MISSES);
        let new = TextCache::default();
        assert!(new.entries.borrow().is_empty());
        write(&new, &second[0], mode);
        assert_eq!(new.misses(), 1, "the new chunk's cache looks up again");
        write(&new, &second[0], mode);
        assert_eq!(new.misses(), 0);
    }
}
