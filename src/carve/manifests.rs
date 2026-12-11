//! Template manifests that the source holds: the `WEVT_TEMPLATE` resource of each event
//! provider's DLL or EXE, a blob that starts with `CRIM` (see the [carve module
//! docs](super#template-manifests)). They are found while the source is scanned, and their
//! templates are listed, so that lone records can use them.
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

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};

use crate::utils::bytes;

/// The magic that a manifest starts with.
pub(super) const MANIFEST_MAGIC: &[u8; 4] = b"CRIM";
/// The size of a manifest's header, and of each of its provider descriptors.
const HEADER_SIZE: usize = 16;
const PROVIDER_DESCRIPTOR_SIZE: usize = 20;
/// The size of a `WEVT` header and of each of its element descriptors.
const WEVT_HEADER_SIZE: usize = 20;
const ELEMENT_DESCRIPTOR_SIZE: usize = 8;
/// The size of a `TTBL` header.
const TTBL_HEADER_SIZE: usize = 12;
/// The size of a `TEMP` header: its BinXML follows it.
pub(super) const TEMP_HEADER_SIZE: usize = 40;
/// The most providers a manifest found in a scan may have. Windows' own have one to a few
/// dozen. Their descriptors (20 KiB at most) are within the 64 KiB that the scan has after
/// each byte it searches, so that a manifest is checked where it is found.
const MAX_PROVIDERS: u32 = 1024;
/// How much of a manifest is read. Windows' largest are a few MiB. A manifest that says it is
/// larger is read up to this, and its templates there are used.
pub(super) const MAX_MANIFEST_SIZE: u32 = 16 << 20;
/// How many manifests are kept. A Windows volume holds a few thousand, with the copies under
/// `WinSxS`.
pub(super) const MAX_MANIFESTS: usize = 1 << 16;
/// How many templates of the manifests are listed in all, and with each GUID. A template with
/// one GUID is the same in each copy of its provider, and the first one of them that can be
/// read is the one used.
const MAX_TEMPLATES: usize = 1 << 20;
const MAX_TEMPLATES_PER_GUID: u8 = 4;

/// A manifest found in the scan: where, and its size as its header says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FoundManifest {
    pub(super) offset: u64,
    pub(super) size: u32,
}

/// A template manifest that [`CarvedEvtx`](super::CarvedEvtx) found in the source: the
/// `WEVT_TEMPLATE` resource of an event provider's DLL or EXE (see the [module
/// docs](super#template-manifests)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CarvedManifest {
    /// Where in the source it starts: its `CRIM` magic.
    pub offset: u64,
    /// Its size, as its header says. The source can hold less of it: it ends there, or the
    /// DLL is fragmented. At most 16 MiB of it is read.
    pub size: u32,
    /// How many template definitions (`TEMP`) of it could be listed. A template is read from
    /// it only when a lone record needs it, so some of these may not parse.
    pub templates: usize,
}

/// A template of a manifest found in the source, read from there when a lone record needs it.
#[derive(Debug, Clone, Copy)]
pub(super) struct ManifestTemplate {
    pub(super) guid: [u8; 16],
    /// Where in the source its manifest, and its `TEMP`, start.
    pub(super) manifest_offset: u64,
    pub(super) offset: u64,
    /// How many bytes of the source it takes, up to where its manifest was read to.
    pub(super) size: u32,
}

/// The size that the manifest at the start of `bytes` says it has, if its start holds up: its
/// version, a provider count from 1 to 1024, a size that holds their descriptors, and a `WEVT`
/// where the first provider descriptor says, which `bytes` must hold. Noise that holds the
/// magic by chance almost never passes.
pub(super) fn manifest_size(bytes: &[u8]) -> Option<u32> {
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
    let providers_end = HEADER_SIZE + count as usize * PROVIDER_DESCRIPTOR_SIZE;
    if (size as usize) < providers_end + WEVT_HEADER_SIZE {
        return None;
    }
    let first = bytes::read_u32_le(bytes, HEADER_SIZE + 16)? as usize;
    if first < providers_end || first + WEVT_HEADER_SIZE > size as usize {
        return None;
    }
    (bytes::read_array::<4>(bytes, first)? == *b"WEVT").then_some(size)
}

/// Lists the templates of a manifest whose first bytes are `blob`: calls `f` with the offset
/// and size of each `TEMP` whose header `blob` holds, and its GUID. The size is cut to what
/// `blob` holds.
///
/// A part that does not hold up is passed over, and the rest is still read: each provider, and
/// each template table, on its own. A template table is read until a template in it does not
/// hold up, as the next one starts where that one ends. Each provider and template table is
/// read once, and all of it takes at most a step for each 4 bytes of `blob`: a crafted manifest
/// whose providers all point at the same bytes costs no more than a real one.
pub(super) fn manifest_templates(blob: &[u8], mut f: impl FnMut(usize, u32, [u8; 16])) {
    let Some(size) = bytes::read_u32_le(blob, 4) else {
        return;
    };
    let blob = &blob[..blob.len().min(size as usize)];
    let mut walk = Walk {
        blob,
        steps: blob.len() / 4,
        providers: HashSet::new(),
        tables: HashSet::new(),
        f: &mut f,
    };
    let count = bytes::read_u32_le(blob, 12).unwrap_or(0);
    for i in 0..count as usize {
        let at = HEADER_SIZE + i * PROVIDER_DESCRIPTOR_SIZE;
        let Some(offset) = bytes::read_u32_le(blob, at + 16) else {
            break;
        };
        if !walk.step() {
            break;
        }
        if walk.providers.insert(offset) {
            walk.provider(offset as usize);
        }
    }
}

struct Walk<'b, 'f> {
    blob: &'b [u8],
    /// How many more descriptors and templates may be read.
    steps: usize,
    providers: HashSet<u32>,
    tables: HashSet<u32>,
    f: &'f mut dyn FnMut(usize, u32, [u8; 16]),
}

impl Walk<'_, '_> {
    fn step(&mut self) -> bool {
        self.steps = self.steps.saturating_sub(1);
        self.steps > 0
    }

    fn sig(&self, at: usize) -> Option<[u8; 4]> {
        bytes::read_array::<4>(self.blob, at)
    }

    fn provider(&mut self, at: usize) {
        if self.sig(at) != Some(*b"WEVT") {
            return;
        }
        let count = bytes::read_u32_le(self.blob, at + 12).unwrap_or(0);
        for i in 0..count as usize {
            let descriptor = at + WEVT_HEADER_SIZE + i * ELEMENT_DESCRIPTOR_SIZE;
            let Some(element) = bytes::read_u32_le(self.blob, descriptor) else {
                return;
            };
            if !self.step() {
                return;
            }
            if self.sig(element as usize) == Some(*b"TTBL") && self.tables.insert(element) {
                self.template_table(element as usize);
            }
        }
    }

    fn template_table(&mut self, at: usize) {
        let blob = self.blob;
        let (Some(size), Some(count)) = (
            bytes::read_u32_le(blob, at + 4),
            bytes::read_u32_le(blob, at + 8),
        ) else {
            return;
        };
        // A size of 0 is taken to mean "to the end", as libfwevt does.
        let end = match size {
            0 => blob.len(),
            size => at.saturating_add(size as usize).min(blob.len()),
        };
        let mut temp = at + TTBL_HEADER_SIZE;
        for _ in 0..count {
            if !self.step() || temp + TEMP_HEADER_SIZE > end || self.sig(temp) != Some(*b"TEMP") {
                return;
            }
            let Some(temp_size) = bytes::read_u32_le(blob, temp + 4) else {
                return;
            };
            if (temp_size as usize) < TEMP_HEADER_SIZE {
                return;
            }
            let guid = bytes::read_array::<16>(blob, temp + 24).expect("in the header");
            let held = (temp_size as usize).min(end - temp) as u32;
            (self.f)(temp, held, guid);
            temp = temp.saturating_add(temp_size as usize);
        }
    }
}

/// Reads the manifests `found` from `source` and lists their templates: each manifest, and the
/// templates that lone records can use, at most 4 with each GUID. One manifest is held at a
/// time.
pub(super) fn index<R: Read + Seek>(
    source: &mut R,
    source_len: u64,
    found: &[FoundManifest],
) -> (Vec<CarvedManifest>, Vec<ManifestTemplate>) {
    let mut manifests = Vec::with_capacity(found.len());
    let mut templates = Vec::new();
    let mut per_guid: HashMap<[u8; 16], u8> = HashMap::new();
    let mut blob = Vec::new();
    let mut full = false;
    for manifest in found {
        let len = u64::from(manifest.size.min(MAX_MANIFEST_SIZE))
            .min(source_len.saturating_sub(manifest.offset)) as usize;
        blob.clear();
        blob.resize(len, 0);
        // What can't be read stays zeros.
        let _ = super::read_or_zero(source, manifest.offset, &mut blob);
        let mut count = 0;
        manifest_templates(&blob, |at, size, guid| {
            count += 1;
            let kept = per_guid.entry(guid).or_insert(0);
            if *kept >= MAX_TEMPLATES_PER_GUID {
                return;
            }
            if templates.len() == MAX_TEMPLATES {
                full = true;
                return;
            }
            *kept += 1;
            templates.push(ManifestTemplate {
                guid,
                manifest_offset: manifest.offset,
                offset: manifest.offset + at as u64,
                size,
            });
        });
        log::debug!(
            "carving: the template manifest at offset {} lists {count} templates",
            manifest.offset
        );
        manifests.push(CarvedManifest {
            offset: manifest.offset,
            size: manifest.size,
            templates: count,
        });
    }
    if full {
        log::warn!(
            "carving: the template manifests list more than {MAX_TEMPLATES} templates; the \
             rest are not used"
        );
    }
    (manifests, templates)
}

/// The BinXML of the template `template`, read from `source`, if it is still there: a `TEMP`
/// with its GUID.
pub(super) fn read_template<R: Read + Seek>(
    source: &mut R,
    template: &ManifestTemplate,
) -> Option<Vec<u8>> {
    let mut bytes = vec![0u8; template.size as usize];
    source
        .seek(std::io::SeekFrom::Start(template.offset))
        .ok()?;
    source.read_exact(&mut bytes).ok()?;
    let same =
        bytes.starts_with(b"TEMP") && bytes::read_array::<16>(&bytes, 24) == Some(template.guid);
    same.then(|| bytes.split_off(TEMP_HEADER_SIZE))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A manifest with one provider whose template table holds `temps`, each `(GUID, BinXML)`.
    fn crafted_manifest(temps: &[([u8; 16], Vec<u8>)]) -> Vec<u8> {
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

    fn listed(blob: &[u8]) -> Vec<(usize, u32, [u8; 16])> {
        let mut out = Vec::new();
        manifest_templates(blob, |at, size, guid| out.push((at, size, guid)));
        out
    }

    #[test]
    fn a_crafted_manifest_lists_its_templates() {
        let blob = crafted_manifest(&[([1; 16], vec![0; 10]), ([2; 16], vec![0; 20])]);
        assert_eq!(manifest_size(&blob), Some(blob.len() as u32));
        let found = listed(&blob);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, 50);
        assert_eq!(found[1].2, [2; 16]);
    }

    #[test]
    fn a_manifest_cut_short_lists_the_templates_it_holds() {
        let blob = crafted_manifest(&[([1; 16], vec![0; 10]), ([2; 16], vec![0; 200])]);
        let found = listed(&blob[..blob.len() - 100]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[1].1, 140);
        let found = listed(&blob[..blob.len() - 220]);
        assert_eq!(found.len(), 1);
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
                let found = listed(blob);
                #[cfg(feature = "wevt_templates")]
                {
                    let manifest =
                        crate::wevt_templates::manifest::CrimManifest::parse(blob).unwrap();
                    let strict: Vec<_> = manifest
                        .templates()
                        .map(|t| (t.offset as usize, t.size, t.guid.to_bytes()))
                        .collect();
                    assert_eq!(found, strict);
                }
                checked += found.len();
            }
        }
        assert!(checked > 100, "{checked}");
    }
}
