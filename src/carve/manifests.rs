//! Template manifests that the source holds: the `WEVT_TEMPLATE` resource of each event
//! provider's DLL or EXE, a blob that starts with `CRIM` (see the [carve module
//! docs](super#template-manifests)). They are found and listed while the source is scanned, so
//! that lone records can use their templates.
//!
//! The manifest format (from libfwevt, "Windows Event manifest binary format"):
//!
//! - `CRIM` header: magic, total size (u32), major and minor version (u16 each), provider count
//!   (u32); then one 20-byte descriptor for each provider: its GUID, and the offset of its
//!   `WEVT` from the start of the manifest.
//! - `WEVT`: magic, size, message ID, element descriptor count (u32 at 12), unknown count; then
//!   one 8-byte descriptor for each element: its offset, and an unknown field. One element is
//!   the template table, `TTBL`.
//! - `TTBL`: magic, size, template count; then the templates, one after the other.
//! - `TEMP`: magic, size, item descriptor count, item name count, items offset, event type,
//!   GUID (at 24); its BinXML from byte 40, with every name inline.
//!
//! This reads them leniently, unlike `wevt_templates::manifest`, which rejects a manifest with
//! any part that does not parse: a manifest carved from a disk image can be cut short where its
//! DLL is fragmented, or overwritten in part, and the templates that are still whole are
//! worth having.
//!
//! # How they are found and read
//!
//! - A `CRIM` magic is a manifest when its header holds up: a version from 1 to 15, 1 to 1024
//!   providers, a size that holds their descriptors, and a `WEVT` provider where the first
//!   descriptor says. Noise rarely passes; each magic costs a few reads of bytes in memory.
//! - Its templates are listed while the block of the source that holds it is in memory, on
//!   the thread that searches the block for lone records: its providers, their template
//!   tables, and each `TEMP` template definition in them, with its GUID and where it is. A
//!   manifest that runs past the end of the block (the scan reads 8 MiB at a time) is read
//!   from the source once the scan is done, up to 16 MiB of it, one at a time and as many
//!   bytes in all as the source has at most. A template is read from the source again when a
//!   lone record needs it. So the memory it takes is a few dozen bytes for each template
//!   listed: at most 4 with each GUID (a template GUID is the same in each copy of a
//!   provider) and 2^20 in all, of at most 2^16 manifests; and one manifest that ran past its
//!   block, while it is listed.
//! - A manifest is read leniently: a part of it that does not hold up (the DLL is fragmented,
//!   or overwritten in part) is passed over, and the rest is still read. A `TEMP` is listed
//!   only when the source holds all of it, as its size says, and its BinXML ends as a
//!   template does, with its root element closed and the end-of-stream token. So a template
//!   cut short, or with zeros over its end, is not taken for one with fewer elements, and
//!   copies of it that do not read do not take the place of one that does. That check
//!   applies to the templates of the WEVT cache too.
//! - Each `CRIM` magic whose header holds up is read, also one inside a manifest found before
//!   it: what a crafted or damaged manifest says about its size does not hide the manifests
//!   after it. Reading a manifest takes a step for each descriptor and template (of each
//!   provider, the first 64 element descriptors), and at most a step for each 4 of its bytes;
//!   the manifests of a block of the scan take at most a step for each 4 bytes of the block.
//!   When the steps run out, a warning says which manifests were not read whole.
//! - A manifest that lists no template is left out of `CarvedEvtx::template_manifests`.
//! - Each kind of source keeps its own 4 templates with each GUID to try, so templates of
//!   lone records or carved chunks that can't be read do not keep out those of the manifests.
//! - The bytes that carved chunks hold are not searched, nor the NTFS-compressed data that
//!   chunks are decoded from. A binary that NTFS compressed (or that Windows compressed with
//!   WOF/XPRESS, as it does many system files) is not decoded: its manifest is not found.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use super::lone::CANDIDATES_KEPT;
use super::portable::{Names, read_wevt_template};
use crate::utils::bytes;

/// The magic that a manifest starts with.
pub(super) const MANIFEST_MAGIC: &[u8; 4] = b"CRIM";
/// The size of a `TEMP` header: its BinXML follows it.
pub(crate) const TEMP_HEADER_SIZE: usize = 40;
/// The size of a manifest's header, and of each of its provider descriptors.
const HEADER_SIZE: usize = 16;
const PROVIDER_DESCRIPTOR_SIZE: usize = 20;
/// The size of a `WEVT` header and of each of its element descriptors.
const WEVT_HEADER_SIZE: usize = 20;
const ELEMENT_DESCRIPTOR_SIZE: usize = 8;
/// The size of a `TTBL` header.
const TTBL_HEADER_SIZE: usize = 12;
/// How many element descriptors of a `WEVT` are read. Windows writes one for each kind of
/// element (channels, events, keywords, levels, maps, opcodes, tasks, templates): fewer than
/// a dozen.
const MAX_ELEMENTS: u32 = 64;
/// The most providers a manifest found in a scan may have. Windows' own have one to a few
/// dozen. Their descriptors (20 KiB at most) are within the 64 KiB that the scan has after
/// each byte it searches, so that a manifest is checked where it is found.
const MAX_PROVIDERS: u32 = 1024;
/// How much of a manifest is read. Windows' largest are a few MiB. A manifest that says it is
/// larger is read up to this, and its templates there are used.
const MAX_MANIFEST_SIZE: u32 = 16 << 20;
/// How many manifests are kept. A Windows volume holds a few thousand, with the copies under
/// `WinSxS`.
const MAX_MANIFESTS: usize = 1 << 16;
/// How many templates of the manifests are listed in all.
const MAX_TEMPLATES: usize = 1 << 20;

/// A template manifest that [`CarvedEvtx`](super::CarvedEvtx) found in the source: the
/// `WEVT_TEMPLATE` resource of an event provider's DLL or EXE (see
/// [Template manifests](super#template-manifests)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CarvedManifest {
    /// The source offset of the manifest's `CRIM` magic.
    pub offset: u64,
    /// The manifest's size as its header declares it. The source can hold less: it ends
    /// first, or the DLL is fragmented. At most 16 MiB of a manifest is read.
    pub declared_size: u32,
    /// How many template definitions (`TEMP`) of the manifest the source holds whole. Never
    /// 0: a manifest without any is not listed. Not all of them are used for lone records:
    /// each is read during the scan, and one that does not read as a whole template is
    /// dropped, as is one past the first 4 kept with its GUID or past the 2^20 kept from all
    /// manifests.
    pub listed_template_count: usize,
}

/// A template of a manifest found in the source, read from there when a lone record needs it.
#[derive(Debug, Clone, Copy)]
pub(super) struct ManifestTemplate {
    pub(super) guid: [u8; 16],
    /// Where in the source its manifest, and its `TEMP`, start.
    pub(super) manifest_offset: u64,
    pub(super) offset: u64,
    /// Its size, as its header says, all of which the source held.
    pub(super) size: u32,
}

/// A `TEMP` that a manifest holds whole: its offset in the manifest, its size and its GUID.
type Temp = (u32, u32, [u8; 16]);

/// A manifest found in a block of the scan, and listed there.
pub(super) struct BlockManifest {
    offset: u64,
    size: u32,
    /// Its templates, when the block held each part of it that was read; else it is read
    /// again from the source once the scan is done.
    temps: Option<Vec<Temp>>,
}

/// How many steps reading a manifest of which `held` bytes are there may take: one for each
/// 4 of its bytes. Each step reads a descriptor (8 or 20 bytes) or a template (40 at least),
/// so a manifest whose parts are where they belong takes fewer.
fn manifest_steps(held: usize) -> usize {
    held / 4
}

/// How much of a manifest that says it has `size` bytes is read.
fn read_len(size: u32) -> u32 {
    size.min(MAX_MANIFEST_SIZE)
}

/// The size that the manifest at the start of `bytes` says it has, if its start holds up: its
/// version, a provider count from 1 to 1024, a size that holds their descriptors, and a `WEVT`
/// where the first provider descriptor says, which `bytes` must hold. Noise that holds the
/// magic by chance almost never passes.
fn manifest_size(bytes: &[u8]) -> Option<u32> {
    if !bytes.starts_with(MANIFEST_MAGIC) {
        return None;
    }
    let size = bytes::read_u32_le(bytes, 4)?;
    let major = bytes::read_u16_le(bytes, 8)?;
    let minor = bytes::read_u16_le(bytes, 10)?;
    let count = bytes::read_u32_le(bytes, 12)?;
    // Windows writes 3.1 and 5.1.
    if !(1..=15).contains(&major) || minor > 15 || !(1..=MAX_PROVIDERS).contains(&count) {
        return None;
    }
    // At most 16 + 20 * 1024: no overflow.
    let providers_end = HEADER_SIZE + count as usize * PROVIDER_DESCRIPTOR_SIZE;
    let size_usize = size as usize;
    if size_usize < providers_end + WEVT_HEADER_SIZE {
        return None;
    }
    let first = bytes::read_u32_le(bytes, HEADER_SIZE + 16)? as usize;
    if first < providers_end || first.saturating_add(WEVT_HEADER_SIZE) > size_usize {
        return None;
    }
    (bytes::read_sig(bytes, first)? == *b"WEVT").then_some(size)
}

/// Finds the manifests at `hits` (in order) of `block`, the bytes of the source at `start`,
/// and lists their templates. `at_end` says that the block ends where the source does.
///
/// Each hit whose start holds up is read, also one inside a manifest found before it: what a
/// manifest says about its size and its parts is not trusted to hide anything. Reading one
/// takes at most a step for each 4 of its bytes that the block holds, and all of them at most
/// a step for each 4 bytes of the block, so that a crafted block costs no more than a real
/// one.
pub(super) fn find_manifests(
    block: &[u8],
    start: u64,
    at_end: bool,
    hits: impl Iterator<Item = u64>,
) -> Vec<BlockManifest> {
    let mut steps = block.len() / 4;
    let mut found = Vec::new();
    for offset in hits {
        let bytes = &block[(offset - start) as usize..];
        let Some(size) = manifest_size(bytes) else {
            continue;
        };
        if steps == 0 {
            log::warn!(
                "carving: the template manifests in the block at offset {start} have too many \
                 parts to read; the one at offset {offset} and those after it in the block are \
                 not used"
            );
            break;
        }
        let len = read_len(size) as usize;
        let held = len.min(bytes.len());
        let share = manifest_steps(held).min(steps);
        let mut left = share;
        let mut temps = Vec::new();
        let cut = walk(&bytes[..held], len, offset, &mut left, |temp| {
            temps.push(temp)
        });
        steps -= share - left;
        found.push(BlockManifest {
            offset,
            size,
            // Read again from the source, it holds what the block left out.
            temps: (at_end || !cut).then_some(temps),
        });
    }
    found
}

/// Lists the templates of the manifest at `offset` whose first bytes are `blob`, of the `len` that are read
/// of it: calls `f` with each `TEMP` that `blob` holds whole. Gives whether a part was left out
/// because it lies past `blob`, within `len`.
///
/// A part that does not hold up is passed over, and the rest is still read: each provider, and
/// each template table, on its own. A template table is read until a template in it does not
/// hold up, as the next one starts where that one ends. Each provider and template table is
/// read once, the first 64 element descriptors of each provider, and each descriptor and
/// template read takes one of `steps`. When the steps run out, a warning says so.
fn walk(blob: &[u8], len: usize, offset: u64, steps: &mut usize, mut f: impl FnMut(Temp)) -> bool {
    let size = bytes::read_u32_le(blob, 4).unwrap_or(0) as usize;
    let mut walk = Walk {
        blob: &blob[..blob.len().min(size)],
        len: len.min(size),
        steps,
        cut: false,
        // Without it, providers that are all the same one would each read its descriptors,
        // and use up the steps for nothing.
        providers: HashSet::new(),
        tables: HashSet::new(),
        f: &mut f,
    };
    let count = bytes::read_u32_le(blob, 12).unwrap_or(0) as usize;
    for i in 0..count {
        let at = HEADER_SIZE.saturating_add(i.saturating_mul(PROVIDER_DESCRIPTOR_SIZE));
        let Some(descriptor) = walk.read::<PROVIDER_DESCRIPTOR_SIZE>(at) else {
            break;
        };
        if !walk.step() {
            break;
        }
        let wevt = u32::from_le_bytes(bytes::le(&descriptor[16..20]));
        if walk.providers.insert(wevt) {
            walk.provider(wevt as usize);
        }
    }
    if *walk.steps == 0 {
        log::warn!(
            "carving: the template manifest at offset {offset} has more parts than can be \
             read; only those read first are used"
        );
    }
    walk.cut
}

struct Walk<'b, 's, 'f> {
    blob: &'b [u8],
    /// How much of the manifest is read: past `blob`, it is not there.
    len: usize,
    /// How many more descriptors and templates may be read.
    steps: &'s mut usize,
    /// Whether a part was left out because it lies past `blob`.
    cut: bool,
    providers: HashSet<u32>,
    tables: HashSet<u32>,
    f: &'f mut dyn FnMut(Temp),
}

impl Walk<'_, '_, '_> {
    fn step(&mut self) -> bool {
        *self.steps = self.steps.saturating_sub(1);
        *self.steps > 0
    }

    /// The `N` bytes at `at`, if `blob` holds them.
    fn read<const N: usize>(&mut self, at: usize) -> Option<[u8; N]> {
        let read = bytes::read_array::<N>(self.blob, at);
        if read.is_none() && at.saturating_add(N) <= self.len {
            self.cut = true;
        }
        read
    }

    fn provider(&mut self, at: usize) {
        let Some(header) = self.read::<WEVT_HEADER_SIZE>(at) else {
            return;
        };
        if !header.starts_with(b"WEVT") {
            return;
        }
        let count = u32::from_le_bytes(bytes::le(&header[12..16])).min(MAX_ELEMENTS);
        let descriptors = at.saturating_add(WEVT_HEADER_SIZE);
        for i in 0..count as usize {
            let at = descriptors.saturating_add(i.saturating_mul(ELEMENT_DESCRIPTOR_SIZE));
            let Some(descriptor) = self.read::<ELEMENT_DESCRIPTOR_SIZE>(at) else {
                return;
            };
            if !self.step() {
                return;
            }
            let element = u32::from_le_bytes(bytes::le(&descriptor[..4]));
            if self.read::<4>(element as usize) == Some(*b"TTBL") && self.tables.insert(element) {
                self.template_table(element as usize);
            }
        }
    }

    fn template_table(&mut self, at: usize) {
        let Some(header) = self.read::<TTBL_HEADER_SIZE>(at) else {
            return;
        };
        let size = u32::from_le_bytes(bytes::le(&header[4..8])) as usize;
        let count = u32::from_le_bytes(bytes::le(&header[8..12]));
        // A size of 0 is taken to mean "to the end", as libfwevt does.
        let end = match size {
            0 => self.len,
            size => at.saturating_add(size).min(self.len),
        };
        let mut temp = at.saturating_add(TTBL_HEADER_SIZE);
        for _ in 0..count {
            if !self.step() {
                return;
            }
            let Some(header) = self.read::<TEMP_HEADER_SIZE>(temp) else {
                return;
            };
            let temp_size = u32::from_le_bytes(bytes::le(&header[4..8]));
            let temp_end = temp.saturating_add(temp_size as usize);
            if !header.starts_with(b"TEMP") || (temp_size as usize) < TEMP_HEADER_SIZE {
                return;
            }
            // A template that is not all there would read as one that ends early.
            if temp_end > end || temp_end > self.blob.len() {
                if temp_end <= end {
                    self.cut = true;
                }
                return;
            }
            (self.f)((temp as u32, temp_size, bytes::le(&header[24..40])));
            temp = temp_end;
        }
    }
}

/// The manifests found in the scan, as the blocks of the source are searched in order, and the
/// templates that lone records can use.
#[derive(Default)]
pub(super) struct ManifestScan {
    manifests: Vec<CarvedManifest>,
    /// Those that the block they were found in did not hold whole: where, and their size.
    unlisted: Vec<(u64, u32)>,
    templates: Vec<ManifestTemplate>,
    /// How many templates with each GUID are listed: no more than a lone record's template is
    /// looked for in. Only templates that read as whole ones count.
    per_guid: HashMap<[u8; 16], usize>,
    full: bool,
    /// Where the last manifest taken starts: a block finds again those in the bytes that it
    /// shares with the block before it.
    last: Option<u64>,
}

/// The manifests found, and the templates that lone records can use.
#[derive(Default)]
pub(super) struct Manifests {
    pub(super) manifests: Vec<CarvedManifest>,
    pub(super) templates: Vec<ManifestTemplate>,
}

impl ManifestScan {
    /// Whether more manifests may be kept.
    pub(super) fn wants_more(&self) -> bool {
        self.manifests.len() + self.unlisted.len() < MAX_MANIFESTS
    }

    /// Takes the manifests that the search of `block`, the bytes of the source at `start`,
    /// found, in order.
    pub(super) fn take(&mut self, block: &[u8], start: u64, found: Vec<BlockManifest>) {
        for manifest in found {
            if self.last.is_some_and(|last| manifest.offset <= last) {
                continue;
            }
            if !self.wants_more() {
                log::warn!(
                    "carving: more than {MAX_MANIFESTS} template manifests; the one at offset \
                     {} and those after it are not used",
                    manifest.offset
                );
                return;
            }
            self.last = Some(manifest.offset);
            match manifest.temps {
                Some(temps) => {
                    let blob = &block[(manifest.offset - start) as usize..];
                    self.list(manifest.offset, manifest.size, &temps, blob);
                }
                None => self.unlisted.push((manifest.offset, manifest.size)),
            }
        }
    }

    /// Lists the templates `temps` of the manifest at `offset`, whose bytes start `blob`. Of
    /// each GUID, the first that read as whole templates are kept.
    fn list(&mut self, offset: u64, size: u32, temps: &[Temp], blob: &[u8]) {
        if temps.is_empty() {
            return;
        }
        // Names are checked as when a lone record's template is read from here.
        let mut names = Names::checked();
        for &(at, temp_size, guid) in temps {
            if self.templates.len() == MAX_TEMPLATES {
                self.full = true;
                break;
            }
            let kept = self.per_guid.get(&guid).copied().unwrap_or(0);
            if kept == CANDIDATES_KEPT {
                continue;
            }
            // `walk` lists only templates that `blob` holds whole.
            let fragment =
                &blob[at as usize + TEMP_HEADER_SIZE..][..temp_size as usize - TEMP_HEADER_SIZE];
            if read_wevt_template(guid, fragment, &mut names).is_err() {
                log::debug!(
                    "carving: the template at offset {} of a manifest does not read as a whole \
                     one",
                    offset + u64::from(at)
                );
                continue;
            }
            self.per_guid.insert(guid, kept + 1);
            self.templates.push(ManifestTemplate {
                guid,
                manifest_offset: offset,
                offset: offset + u64::from(at),
                size: temp_size,
            });
        }
        log::debug!(
            "carving: the template manifest at offset {offset} lists {} templates",
            temps.len()
        );
        self.manifests.push(CarvedManifest {
            offset,
            declared_size: size,
            listed_template_count: temps.len(),
        });
    }

    /// Reads the manifests that their block did not hold whole from `source` (one at a time,
    /// and as many bytes in all as the source has at most) and lists them too.
    pub(super) fn finish<R: Read + Seek>(mut self, source: &mut R, source_len: u64) -> Manifests {
        let mut budget = source_len;
        let mut blob = Vec::new();
        for (offset, size) in std::mem::take(&mut self.unlisted) {
            let len = u64::from(read_len(size)).min(source_len.saturating_sub(offset));
            if len > budget {
                log::warn!(
                    "carving: the template manifests that cross the scan's blocks are too many \
                     to read; the one at offset {offset} and those after it are not used"
                );
                break;
            }
            budget -= len;
            // `read_or_zero` writes each byte: what can't be read is zeros.
            blob.resize(len as usize, 0);
            let _ = super::read_or_zero(source, offset, &mut blob);
            let mut steps = manifest_steps(blob.len());
            let mut temps = Vec::new();
            walk(&blob, blob.len(), offset, &mut steps, |temp| {
                temps.push(temp)
            });
            self.list(offset, size, &temps, &blob);
        }
        if self.full {
            log::warn!(
                "carving: the template manifests list more than {MAX_TEMPLATES} templates; the \
                 rest are not used"
            );
        }
        self.manifests
            .sort_unstable_by_key(|manifest| manifest.offset);
        Manifests {
            manifests: self.manifests,
            templates: self.templates,
        }
    }
}

/// The BinXML of the template `template`, read from `source`, if it is still there: a `TEMP`
/// with its size and GUID.
pub(super) fn read_template<R: Read + Seek>(
    source: &mut R,
    template: &ManifestTemplate,
) -> Option<Vec<u8>> {
    let mut bytes = vec![0u8; template.size as usize];
    source
        .seek(std::io::SeekFrom::Start(template.offset))
        .ok()?;
    source.read_exact(&mut bytes).ok()?;
    let same = bytes.starts_with(b"TEMP")
        && bytes::read_u32_le(&bytes, 4) == Some(template.size)
        && bytes::read_array::<16>(&bytes, 24) == Some(template.guid);
    same.then(|| bytes.split_off(TEMP_HEADER_SIZE))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A manifest with one provider whose template table holds `temps`, each `(GUID, BinXML)`.
    pub(in crate::carve) fn crafted_manifest(temps: &[([u8; 16], Vec<u8>)]) -> Vec<u8> {
        let provider = HEADER_SIZE + PROVIDER_DESCRIPTOR_SIZE;
        let ttbl = provider + WEVT_HEADER_SIZE + ELEMENT_DESCRIPTOR_SIZE;
        let mut table = Vec::new();
        for (guid, binxml) in temps {
            let size = (TEMP_HEADER_SIZE + binxml.len()) as u32;
            let at = (ttbl + TTBL_HEADER_SIZE + table.len()) as u32;
            table.extend_from_slice(b"TEMP");
            table.extend_from_slice(&size.to_le_bytes());
            table.extend_from_slice(&0u32.to_le_bytes());
            table.extend_from_slice(&0u32.to_le_bytes());
            table.extend_from_slice(&(at + size).to_le_bytes());
            table.extend_from_slice(&0u32.to_le_bytes());
            table.extend_from_slice(guid);
            table.extend_from_slice(binxml);
        }
        let ttbl_size = (TTBL_HEADER_SIZE + table.len()) as u32;
        let total = (ttbl + ttbl_size as usize) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"CRIM");
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&5u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&[0x11; 16]);
        out.extend_from_slice(&(provider as u32).to_le_bytes());
        out.extend_from_slice(b"WEVT");
        out.extend_from_slice(&((WEVT_HEADER_SIZE + ELEMENT_DESCRIPTOR_SIZE) as u32).to_le_bytes());
        out.extend_from_slice(&u32::MAX.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(ttbl as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(b"TTBL");
        out.extend_from_slice(&ttbl_size.to_le_bytes());
        out.extend_from_slice(&(temps.len() as u32).to_le_bytes());
        out.extend(table);
        out
    }

    /// The templates that `blob` holds whole, and whether a part of it is past its end.
    fn listed(blob: &[u8], len: usize) -> (Vec<Temp>, bool) {
        let mut out = Vec::new();
        let mut steps = usize::MAX;
        let cut = walk(blob, len, 0, &mut steps, |temp| out.push(temp));
        (out, cut)
    }

    /// The GUID and BinXML of the smallest template of the sample providers' manifests.
    pub(in crate::carve) fn sample_template() -> ([u8; 16], Vec<u8>) {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/samples/dlls");
        let mut smallest: Option<([u8; 16], Vec<u8>)> = None;
        for entry in std::fs::read_dir(dir).unwrap() {
            let dll = std::fs::read(entry.unwrap().path()).unwrap();
            for at in memchr::memmem::find_iter(&dll, MANIFEST_MAGIC) {
                let Some(size) = manifest_size(&dll[at..]) else {
                    continue;
                };
                let blob = &dll[at..at + size as usize];
                for (temp, temp_size, guid) in listed(blob, blob.len()).0 {
                    let temp = &blob[temp as usize..][..temp_size as usize];
                    if smallest
                        .as_ref()
                        .is_none_or(|(_, s)| s.len() > temp.len() - 40)
                    {
                        smallest = Some((guid, temp[TEMP_HEADER_SIZE..].to_vec()));
                    }
                }
            }
        }
        smallest.expect("the sample DLLs hold manifests (git lfs pull)")
    }

    /// The manifests that a scan of `source` as one block finds, as `CarvedEvtx` lists them.
    fn scanned(source: &[u8]) -> Manifests {
        let hits = memchr::memmem::find_iter(source, MANIFEST_MAGIC).map(|at| at as u64);
        let mut scan = ManifestScan::default();
        scan.take(source, 0, find_manifests(source, 0, true, hits));
        scan.finish(&mut std::io::Cursor::new(source), source.len() as u64)
    }

    #[test]
    fn a_crafted_manifest_lists_its_templates() {
        let blob = crafted_manifest(&[([1; 16], vec![0; 10]), ([2; 16], vec![0; 20])]);
        assert_eq!(manifest_size(&blob), Some(blob.len() as u32));
        let (found, cut) = listed(&blob, blob.len());
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, 50);
        assert_eq!(found[1].2, [2; 16]);
        assert!(!cut);
    }

    #[test]
    fn a_manifest_cut_short_lists_the_templates_it_holds_whole() {
        let blob = crafted_manifest(&[([1; 16], vec![0; 10]), ([2; 16], vec![0; 200])]);
        // The second template is cut: it is left out.
        let (found, cut) = listed(&blob[..blob.len() - 100], blob.len());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].2, [1; 16]);
        // Read again whole, it lists the second one too.
        assert!(cut);
    }

    #[test]
    fn the_samples_manifests_list_as_the_strict_parser_does() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/samples/dlls");
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let dll = std::fs::read(entry.unwrap().path()).unwrap();
            // A Git LFS pointer holds no manifest.
            for at in memchr::memmem::find_iter(&dll, MANIFEST_MAGIC) {
                let Some(size) = manifest_size(&dll[at..]) else {
                    continue;
                };
                let blob = &dll[at..at + size as usize];
                let (found, cut) = listed(blob, blob.len());
                assert!(!cut);
                // Each reads as a whole template.
                for &(at, size, guid) in &found {
                    let temp = &blob[at as usize..][..size as usize];
                    let fragment = &temp[TEMP_HEADER_SIZE..];
                    read_wevt_template(guid, fragment, &mut Names::checked()).unwrap();
                }
                #[cfg(feature = "wevt_templates")]
                {
                    let manifest =
                        crate::wevt_templates::manifest::CrimManifest::parse(blob).unwrap();
                    let strict: Vec<_> = manifest
                        .templates()
                        .map(|t| (t.offset, t.size, t.guid.to_bytes()))
                        .collect();
                    assert_eq!(found, strict);
                }
                checked += found.len();
            }
        }
        assert!(checked > 100, "{checked}");
    }

    /// A manifest whose size is 4 GiB and whose provider says it has 2^32 elements.
    fn crafted_header() -> Vec<u8> {
        let mut fake = crafted_manifest(&[]);
        fake[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let provider = HEADER_SIZE + PROVIDER_DESCRIPTOR_SIZE;
        fake[provider + 12..provider + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        fake
    }

    #[test]
    fn a_crafted_block_of_manifests_takes_linear_steps() {
        // Manifests 64 bytes apart that each say they reach to the end of the block, with
        // 2^32 elements: each is read, as far as the block's steps go.
        let mut fake = crafted_header();
        fake.resize(64, 0);
        let block: Vec<u8> = fake.iter().copied().cycle().take(4 << 20).collect();
        let hits = memchr::memmem::find_iter(&block, MANIFEST_MAGIC).map(|at| at as u64);
        let found = find_manifests(&block, 0, false, hits);
        // Each takes 65 steps at most (its provider, and 64 element descriptors), and the
        // block has a step for each 4 bytes: about a quarter of them are read.
        assert!((1 << 13..1 << 16).contains(&found.len()), "{}", found.len());
        // All of each is in the block: none is read again.
        assert!(
            found
                .iter()
                .all(|manifest| manifest.temps == Some(Vec::new()))
        );
    }

    #[test]
    fn a_crafted_manifest_does_not_hide_the_manifest_after_it() {
        let (guid, binxml) = sample_template();
        let real = crafted_manifest(&[(guid, binxml)]);
        let mut block = crafted_header();
        block.extend_from_slice(&real);
        block.resize(1 << 20, 0);
        let found = scanned(&block);
        let offsets: Vec<u64> = found.manifests.iter().map(|m| m.offset).collect();
        assert_eq!(offsets, [crafted_header().len() as u64]);
        assert_eq!(found.templates.len(), 1);
        // Nor one that holds a whole template itself.
        let mut block = crafted_manifest(&[(guid, sample_template().1)]);
        block[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let provider = HEADER_SIZE + PROVIDER_DESCRIPTOR_SIZE;
        block[provider + 12..provider + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        let first = block.len();
        block.extend_from_slice(&real);
        block.resize(1 << 20, 0);
        let found = scanned(&block);
        let offsets: Vec<u64> = found.manifests.iter().map(|m| m.offset).collect();
        assert_eq!(offsets, [0, first as u64]);
    }

    #[test]
    fn copies_of_a_template_that_do_not_read_keep_out_no_whole_one() {
        let (guid, binxml) = sample_template();
        // Zeros over its BinXML: it does not read as a template.
        let cut = vec![0; binxml.len()];
        let mut temps = vec![(guid, cut); CANDIDATES_KEPT];
        temps.push((guid, binxml));
        let found = scanned(&crafted_manifest(&temps));
        assert_eq!(
            found.manifests[0].listed_template_count,
            CANDIDATES_KEPT + 1
        );
        let template = &found.templates[..];
        assert_eq!(template.len(), 1);
        let fifth = crafted_manifest(&temps).len() - TEMP_HEADER_SIZE - temps[4].1.len();
        assert_eq!(template[0].offset, fifth as u64);
    }

    #[test]
    fn templates_past_the_cap_add_no_guids() {
        let mut scan = ManifestScan::default();
        let (_, binxml) = sample_template();
        let mut blob = vec![0; TEMP_HEADER_SIZE];
        blob.extend_from_slice(&binxml);
        let temps: Vec<Temp> = (0..MAX_TEMPLATES as u32 + 1000)
            .map(|i| {
                let mut guid = [0u8; 16];
                guid[..4].copy_from_slice(&i.to_le_bytes());
                (0, blob.len() as u32, guid)
            })
            .collect();
        scan.list(0, 100, &temps, &blob);
        assert!(scan.full);
        assert_eq!(scan.templates.len(), MAX_TEMPLATES);
        assert_eq!(scan.per_guid.len(), MAX_TEMPLATES);
    }
}
