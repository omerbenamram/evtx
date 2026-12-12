use std::cell::OnceCell;
use std::fmt;

use ahash::AHashMap;
use log::{trace, warn};

use crate::ChunkOffset;
use crate::binxml::name::{BinXmlName, read_name_link};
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

    pub(crate) fn get_cached_string(&self, offset: ChunkOffset) -> Option<&BinXmlName> {
        self.cache().get_cached_string(offset)
    }
}

impl fmt::Debug for LazyStringCache<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.cache(), f)
    }
}

#[derive(Debug)]
pub(crate) struct StringCache(AHashMap<ChunkOffset, BinXmlName>);

impl StringCache {
    /// Read the names of the chunk's string table: `offsets` are its buckets, each the offset
    /// of a chain of names.
    pub(crate) fn populate(data: &[u8], offsets: &[ChunkOffset]) -> Self {
        Self::read(data, offsets, true)
    }

    /// Like [`StringCache::populate`], with a switch for warnings and trace messages.
    fn read(data: &[u8], offsets: &[ChunkOffset], log: bool) -> Self {
        // Room for about two names in each used bucket, so that the map rarely grows. There
        // are 64 buckets at most, which bounds the initial reservation at 128 entries.
        let used = offsets.iter().filter(|&&offset| offset > 0).count();
        let mut cache = AHashMap::with_capacity(used * 2);

        for &offset in offsets.iter().filter(|&&offset| offset > 0) {
            // The cache only saves decoding a name again: a name that isn't in it is read
            // from the chunk when a record uses it. So a damaged bucket ends its own chain
            // and nothing else, and the records that don't use its names are unaffected.
            if let Err(err) = Self::read_chain(data, offset, &mut cache, log)
                && log
            {
                warn!("String table chain at offset {offset} is damaged: {err}");
            }
        }

        StringCache(cache)
    }

    /// Cache the names of the chain that starts at `offset`, up to its end or the first name
    /// that can't be read.
    fn read_chain(
        data: &[u8],
        offset: ChunkOffset,
        cache: &mut AHashMap<ChunkOffset, BinXmlName>,
        log: bool,
    ) -> DeserializationResult<()> {
        let mut cursor = ByteCursor::with_pos(data, offset as usize)?;

        loop {
            let string_position = cursor.pos() as ChunkOffset;
            let next_string = read_name_link(&mut cursor)?;
            let name = BinXmlName::from_cursor(&mut cursor)?;

            cache.insert(string_position, name);

            if log {
                trace!("\tNext string will be at {:?}", next_string);
            }

            match next_string {
                // A string read already ends the chain: the strings after it were read with
                // it, and a damaged chain that links back to it would go round forever.
                Some(offset) if !cache.contains_key(&offset) => {
                    cursor.set_pos(offset as usize, "next xml string")?;
                }
                _ => return Ok(()),
            }
        }
    }

    pub(crate) fn get_cached_string(&self, offset: ChunkOffset) -> Option<&BinXmlName> {
        self.0.get(&offset)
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
            assert_eq!(cache.get_cached_string(offset).unwrap().as_str(), name);
        }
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
            assert_eq!(cache.get_cached_string(offset).unwrap().as_str(), name);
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
        assert_eq!(first.as_str(), "B");
        assert!(lazy.cache.get().is_some());
        assert!(std::ptr::eq(first, lazy.get_cached_string(48).unwrap()));
        assert_eq!(lazy.get_cached_string(16).unwrap().as_str(), "A");
        assert!(lazy.get_cached_string(80).is_none());
        assert_eq!(
            format!("{lazy:?}"),
            format!("{:?}", lazy.cache.get().unwrap())
        );

        let eager = LazyStringCache::with_eager(&data, &offsets, true);
        assert_eq!(eager.cache.get().unwrap().0.len(), 2);
    }
}
