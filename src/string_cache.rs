use std::cell::OnceCell;
use std::fmt;

use ahash::AHashMap;
use log::{trace, warn};

use crate::ChunkOffset;
use crate::binxml::name::{is_xml_name, read_name_link};
use crate::err::DeserializationResult;
use crate::utils::ByteCursor;

/// A chunk's string table, read the first time a record looks up a name in it. Records
/// rendered from programs compiled in other chunks often never do.
pub(crate) struct LazyStringCache<'chunk> {
    data: &'chunk [u8],
    offsets: &'chunk [ChunkOffset],
    cache: OnceCell<StringCache>,
}

impl<'chunk> LazyStringCache<'chunk> {
    /// The table of `data`, whose buckets are `offsets`. When a logger can show its warnings,
    /// it is read now, so that they come when the chunk is opened, as they always did.
    pub(crate) fn new(data: &'chunk [u8], offsets: &'chunk [ChunkOffset]) -> Self {
        Self::with_eager(data, offsets, log::max_level() >= log::Level::Warn)
    }

    pub(crate) fn with_eager(
        data: &'chunk [u8],
        offsets: &'chunk [ChunkOffset],
        eager: bool,
    ) -> Self {
        let table = LazyStringCache {
            data,
            offsets,
            cache: OnceCell::new(),
        };
        if eager {
            table
                .cache
                .get_or_init(|| StringCache::populate(data, offsets));
        }
        table
    }

    fn cache(&self) -> &StringCache {
        // Keep a deferred read quiet even if logging has since been enabled.
        self.cache
            .get_or_init(|| StringCache::read(self.data, self.offsets, false))
    }

    pub(crate) fn get_cached_string(&self, offset: ChunkOffset) -> Option<CachedName<'_>> {
        self.cache().get_cached_string(offset)
    }
}

impl fmt::Debug for LazyStringCache<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.cache(), f)
    }
}

/// A name of a chunk's string table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CachedName<'t> {
    pub(crate) value: &'t str,
    /// Whether `value` is an XML name, which is what the renderers can write. It is checked
    /// once, when the table is read: a chunk's records use each of its names many times over.
    pub(crate) is_xml_name: bool,
}

/// Where a name is in the table's `text`.
struct NameSpan {
    /// The text is capped far below 4 GiB (see [`max_text`]).
    start: u32,
    len: u32,
    is_xml_name: bool,
}

/// The names of a chunk's string table by their offsets, in one buffer for all of them.
pub(crate) struct StringCache {
    text: String,
    names: AHashMap<ChunkOffset, NameSpan>,
}

impl fmt::Debug for StringCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self.names.iter();
        f.debug_map()
            .entries(names.map(|(offset, span)| (offset, self.name(span).value)))
            .finish()
    }
}

/// The most text a string table takes into the cache, but for the name that passes it. Names
/// that don't overlap decode to at most 3 bytes for each 2 bytes of the chunk. A table with more
/// text than that is crafted, with names that share their bytes: the first of each bucket can,
/// which is megabytes for 64 buckets. The rest of its names stay out of the cache.
fn max_text(data: &[u8]) -> usize {
    data.len() / 2 * 3
}

impl StringCache {
    /// Read the names of the chunk's string table: `offsets` are its buckets, each the offset
    /// of a chain of names.
    pub(crate) fn populate(data: &[u8], offsets: &[ChunkOffset]) -> Self {
        Self::read(data, offsets, true)
    }

    /// Like [`StringCache::populate`], with a switch for warnings and trace messages.
    fn read(data: &[u8], offsets: &[ChunkOffset], log: bool) -> Self {
        // Room for about two names in each used bucket, of about 16 letters, so that neither
        // grows often. There are 64 buckets at most, which bounds the initial reservation at
        // 128 entries and 2 KiB.
        let used = offsets.iter().filter(|&&offset| offset > 0).count();
        let mut cache = StringCache {
            text: String::with_capacity(used * 2 * 16),
            names: AHashMap::with_capacity(used * 2),
        };

        for &offset in offsets.iter().filter(|&&offset| offset > 0) {
            // The cache only saves decoding a name again: a name that isn't in it is read
            // from the chunk when a record uses it. So a damaged bucket ends its own chain
            // and nothing else, and the records that don't use its names are unaffected.
            if let Err(err) = cache.read_chain(data, offset, log)
                && log
            {
                warn!("String table chain at offset {offset} is damaged: {err}");
            }
            if cache.text.len() > max_text(data) {
                if log {
                    warn!(
                        "The string table holds more text than its chunk can: \
                         the rest of its names are not cached"
                    );
                }
                break;
            }
        }

        cache
    }

    /// Cache the names of the chain that starts at `offset`, up to its end or the first name
    /// that can't be read.
    fn read_chain(
        &mut self,
        data: &[u8],
        offset: ChunkOffset,
        log: bool,
    ) -> DeserializationResult<()> {
        let mut cursor = ByteCursor::with_pos(data, offset as usize)?;

        loop {
            let string_position = cursor.pos() as ChunkOffset;
            // A name read already ends the chain: the names after it were read with it. Reading
            // it again would add its text to the buffer once more, and a damaged chain that
            // links back to it would go round forever.
            if self.names.contains_key(&string_position) || self.text.len() > max_text(data) {
                return Ok(());
            }
            let next_string = read_name_link(&mut cursor)?;
            let start = self.text.len();
            cursor.push_len_prefixed_utf16_string(true, "name", &mut self.text)?;
            let name = &self.text[start..];
            let span = NameSpan {
                start: start as u32,
                len: name.len() as u32,
                is_xml_name: is_xml_name(name),
            };
            self.names.insert(string_position, span);

            if log {
                trace!("\tNext string will be at {:?}", next_string);
            }

            let Some(offset) = next_string else {
                return Ok(());
            };
            cursor.set_pos(offset as usize, "next xml string")?;
        }
    }

    pub(crate) fn get_cached_string(&self, offset: ChunkOffset) -> Option<CachedName<'_>> {
        self.names.get(&offset).map(|span| self.name(span))
    }

    fn name(&self, span: &NameSpan) -> CachedName<'_> {
        CachedName {
            value: &self.text[span.start as usize..][..span.len as usize],
            is_xml_name: span.is_xml_name,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    /// A string table entry at `offset` of `data`: the offset of the next string, a hash, and
    /// the name, length-prefixed and NUL-terminated.
    fn write_entry(data: &mut [u8], offset: usize, next: u32, name: &str) {
        let mut entry = next.to_le_bytes().to_vec();
        entry.extend(0u16.to_le_bytes());
        entry.extend((name.len() as u16).to_le_bytes());
        entry.extend(name.encode_utf16().flat_map(u16::to_le_bytes));
        entry.extend(0u16.to_le_bytes());
        data[offset..offset + entry.len()].copy_from_slice(&entry);
    }

    #[test]
    fn chains_that_link_back_end() {
        // A links to B, and B back to A; C links to itself.
        let mut data = vec![0; 128];
        write_entry(&mut data, 16, 48, "A");
        write_entry(&mut data, 48, 16, "B");
        write_entry(&mut data, 80, 80, "C");

        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || sender.send(StringCache::populate(&data, &[16, 80])));
        let cache = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the walk ends");

        for (offset, name) in [(16, "A"), (48, "B"), (80, "C")] {
            assert_eq!(cache.get_cached_string(offset).unwrap().value, name);
        }
    }

    #[test]
    fn buckets_that_share_a_name_read_it_once() {
        let mut data = vec![0; 128];
        write_entry(&mut data, 16, 48, "First");
        write_entry(&mut data, 48, 0, "Second");

        let cache = StringCache::populate(&data, &[16; 64]);
        assert_eq!(cache.text, "FirstSecond");
        let cache = StringCache::populate(&data, &[48, 16, 48, 16]);
        assert_eq!(cache.text, "SecondFirst");
        assert_eq!(cache.get_cached_string(16).unwrap().value, "First");
    }

    /// Names that share their bytes. A name ends at its first NUL, and a link to another entry
    /// has one, so each of these 64 entries is the only one of its bucket: it lies in a run of
    /// `0x41` bytes, which read as a link that leads nowhere and a name of 16,705 letters.
    /// Together they are 3.2 MB of text.
    #[test]
    fn a_table_of_names_that_overlap_caches_no_more_text_than_a_chunk_can_hold() {
        let mut data = vec![0u8; 65536];
        data[1000..40000].fill(0x41);
        let offsets: Vec<ChunkOffset> = (0..64).map(|i| 1000 + 2 * i).collect();

        let cache = StringCache::populate(&data, &offsets);
        let limit = max_text(&data);
        assert!(cache.text.len() > limit && cache.text.len() < 2 * limit);
        let name = cache.get_cached_string(1000).unwrap().value;
        assert_eq!(name.chars().count(), 0x4141);
        assert_eq!(cache.names.len(), 2);
    }

    #[test]
    fn a_damaged_chain_keeps_the_names_read_before_it_and_the_other_chains() {
        let mut data = vec![0; 128];
        // A links past the end of the chunk, where the second bucket starts too.
        write_entry(&mut data, 16, 4096, "A");
        write_entry(&mut data, 48, 0, "B");
        // D's length runs past the end of the chunk.
        write_entry(&mut data, 80, 0, "D");
        data[86..88].copy_from_slice(&u16::MAX.to_le_bytes());

        let cache = StringCache::populate(&data, &[16, 4096, 80, 48]);

        for (offset, name) in [(16, "A"), (48, "B")] {
            assert_eq!(cache.get_cached_string(offset).unwrap().value, name);
        }
        assert!(cache.get_cached_string(80).is_none());
    }

    #[test]
    fn the_lazy_table_is_read_on_the_first_lookup_and_then_reused() {
        let mut data = vec![0; 128];
        write_entry(&mut data, 16, 48, "A");
        write_entry(&mut data, 48, 0, "B");
        let offsets = [16, 0];

        let lazy = LazyStringCache::with_eager(&data, &offsets, false);
        assert!(lazy.cache.get().is_none());
        let first = lazy.get_cached_string(48).unwrap();
        assert_eq!(first.value, "B");
        assert!(lazy.cache.get().is_some());
        let again = lazy.get_cached_string(48).unwrap();
        assert!(std::ptr::eq(first.value, again.value));
        assert_eq!(lazy.get_cached_string(16).unwrap().value, "A");
        assert!(lazy.get_cached_string(80).is_none());
        assert_eq!(
            format!("{lazy:?}"),
            format!("{:?}", lazy.cache.get().unwrap())
        );

        let eager = LazyStringCache::with_eager(&data, &offsets, true);
        assert_eq!(eager.cache.get().unwrap().names.len(), 2);
    }
}
