use crate::EvtxChunk;
use crate::binxml::BinXmlTemplateValues;
use crate::binxml::compiled::Budget;
use crate::binxml::ir::{
    MAX_BINXML_NESTING, RecordContent, binxml_slice_offset_in, read_template_definition_header_at,
};
use crate::binxml::tokens::{Stream, TokenSink, walk_tokens};
use crate::binxml::value_variant::BinXmlValue;
use crate::err::{DeserializationError, DeserializationResult, EvtxError, Result};
use crate::guid::Guid;
use crate::utils::bytes;
use crate::utils::windows::FileTime;
use std::borrow::Cow;
use std::ops::RangeInclusive;

pub use jiff::Timestamp;
#[allow(unused)]
pub use jiff::tz::Offset;

pub type RecordId = u64;

pub(crate) const EVTX_RECORD_HEADER_SIZE: usize = 24;
pub(crate) const EVTX_RECORD_MAGIC: &[u8; 4] = b"\x2a\x2a\x00\x00";

/// The fields of a record header after its magic, as they are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordHeader {
    /// The record's size, with its header and the copy of its size at its end.
    pub(crate) size: u32,
    pub(crate) event_record_id: u64,
    /// The record's timestamp, as a FILETIME.
    pub(crate) filetime: u64,
}

/// The header of the record that starts at `at` in `bytes`, if `bytes` hold all of it. Its
/// magic is not checked.
pub(crate) fn record_header(bytes: &[u8], at: usize) -> Option<RecordHeader> {
    Some(RecordHeader {
        size: bytes::read_u32_le(bytes, at.checked_add(4)?)?,
        event_record_id: bytes::read_u64_le(bytes, at.checked_add(8)?)?,
        filetime: bytes::read_u64_le(bytes, at.checked_add(16)?)?,
    })
}

impl RecordHeader {
    /// The header of the record that starts at `at` in `buf`, or the error that says what is
    /// wrong: `buf` must hold all of the header, and it must start with a record's magic. Its
    /// time can be any value.
    #[inline]
    pub(crate) fn checked_at(buf: &[u8], at: usize) -> DeserializationResult<RecordHeader> {
        let _ = bytes::slice_r(buf, at, EVTX_RECORD_HEADER_SIZE, "EVTX record header")?;

        let magic = bytes::read_array_r::<4>(buf, at, "record header magic")?;
        if &magic != EVTX_RECORD_MAGIC {
            return Err(DeserializationError::InvalidEvtxRecordHeaderMagic { magic });
        }

        Ok(RecordHeader {
            size: bytes::read_u32_le_r(buf, at + 4, "record.data_size")?,
            event_record_id: bytes::read_u64_le_r(buf, at + 8, "record.event_record_id")?,
            filetime: bytes::read_u64_le_r(buf, at + 16, "record.filetime")?,
        })
    }

    /// The size of the record's BinXML.
    #[inline]
    pub(crate) fn binxml_size(&self) -> Result<u32> {
        binxml_size(self.size)
    }
}

/// The size of the BinXML of a record of `size` bytes: `size` without the record's header and
/// the copy of its size.
#[inline]
fn binxml_size(size: u32) -> Result<u32> {
    let decal = EVTX_RECORD_HEADER_SIZE as u32 + 4;
    if size < decal {
        return Err(EvtxError::InvalidDataSize {
            length: size,
            expected: decal,
        });
    }
    Ok(size - decal)
}

#[derive(Debug, Clone)]
pub struct EvtxRecord<'a> {
    pub chunk: &'a EvtxChunk<'a>,
    pub event_record_id: RecordId,
    /// When the record was written, from its header. A time past 9999-12-30T22:00 UTC is given
    /// as [`Timestamp::MAX`], and `filetime` has the value as it is stored.
    pub timestamp: Timestamp,
    /// The time in the record's header as it is stored, which can be any value.
    pub filetime: FileTime,
    pub(crate) content: RecordContent<'a>,
    /// The nodes it has left to render with, once its content is built (see `ChunkBudget`).
    pub(crate) nodes: usize,
    pub binxml_offset: u64,
    pub binxml_size: u32,
    /// Carved from unallocated chunk space (see `ParserSettings::recover_records`).
    pub recovered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvtxRecordHeader {
    pub data_size: u32,
    pub event_record_id: RecordId,
    /// When the record was written, from its header. A time past 9999-12-30T22:00 UTC is given
    /// as [`Timestamp::MAX`], and `filetime` has the value as it is stored.
    pub timestamp: Timestamp,
    /// The time in the record's header as it is stored, which can be any value.
    pub filetime: FileTime,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerializedEvtxRecord<T> {
    pub event_record_id: RecordId,
    /// When the record was written, from its header. A time past 9999-12-30T22:00 UTC is given
    /// as [`Timestamp::MAX`], and `filetime` has the value as it is stored.
    pub timestamp: Timestamp,
    /// The time in the record's header as it is stored, which can be any value.
    pub filetime: FileTime,
    pub data: T,
    /// Carved from unallocated chunk space (see `ParserSettings::recover_records`).
    pub recovered: bool,
}

impl SerializedEvtxRecord<Vec<u8>> {
    /// Validate the rendered bytes as UTF-8 and convert into a `String` record.
    pub fn into_string_record(self) -> Result<SerializedEvtxRecord<String>> {
        Ok(SerializedEvtxRecord {
            event_record_id: self.event_record_id,
            timestamp: self.timestamp,
            filetime: self.filetime,
            data: String::from_utf8(self.data).map_err(crate::err::SerializationError::from)?,
            recovered: self.recovered,
        })
    }
}

impl SerializedEvtxRecord<String> {
    pub(crate) fn into_json_value(self) -> Result<SerializedEvtxRecord<serde_json::Value>> {
        Ok(SerializedEvtxRecord {
            event_record_id: self.event_record_id,
            timestamp: self.timestamp,
            filetime: self.filetime,
            data: serde_json::from_str(&self.data).map_err(crate::err::SerializationError::from)?,
            recovered: self.recovered,
        })
    }
}

/// Where the record at `at` in a chunk's `data` ends, if it is whole: it starts with a record's
/// magic, its size holds the header and the copy of the size, it ends by `live_end` with that
/// copy, and its ID is in `ids`, the chunk header's range. Its header's time can be any value.
/// This is what the parser takes for a live record when it looks for one past damage, and what
/// carving takes for a record that decoded right.
pub(crate) fn whole_record_end(
    data: &[u8],
    at: usize,
    live_end: usize,
    ids: &RangeInclusive<u64>,
) -> Option<usize> {
    let header = RecordHeader::checked_at(data, at).ok()?;
    let size = header.size as usize;
    let end = at.checked_add(size)?;
    (size >= EVTX_RECORD_HEADER_SIZE + 4
        && end <= live_end.min(data.len())
        && bytes::read_u32_le(data, end - 4) == Some(header.size)
        && ids.contains(&header.event_record_id))
    .then_some(end)
}

impl EvtxRecordHeader {
    pub fn from_bytes_at(buf: &[u8], offset: usize) -> DeserializationResult<EvtxRecordHeader> {
        let header = RecordHeader::checked_at(buf, offset)?;
        let filetime = FileTime(header.filetime);
        Ok(EvtxRecordHeader {
            data_size: header.size,
            event_record_id: header.event_record_id,
            timestamp: filetime.saturating_timestamp(),
            filetime,
        })
    }

    pub fn from_bytes(buf: &[u8]) -> DeserializationResult<EvtxRecordHeader> {
        Self::from_bytes_at(buf, 0)
    }

    pub fn record_data_size(&self) -> Result<u32> {
        binxml_size(self.data_size)
    }
}

/// Render a materialized tree as JSON or XML, within the record's `budget`.
pub(crate) fn render_tree(
    tree: &crate::model::ir::IrTree<'_>,
    settings: &crate::ParserSettings,
    json: bool,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<()> {
    use crate::binxml::compiled::{JsonProgram, TemplateProgram, XmlProgram};
    if json {
        JsonProgram::render_tree(tree, settings, budget, out)
    } else {
        XmlProgram::render_tree(tree, settings, budget, out)
    }
}

impl<'a> EvtxRecord<'a> {
    /// Consumes the record and returns the rendered JSON as a `serde_json::Value`.
    pub fn into_json_value(self) -> Result<SerializedEvtxRecord<serde_json::Value>> {
        self.into_json()?.into_json_value()
    }

    /// Render the record through the compiled-template machinery: cached
    /// program when the record's templates compile (the common case), the
    /// same materialized walker otherwise. With an `.MTA` file or a message
    /// catalog set, the record's tree gets its `RenderingInfo` and is rendered
    /// instead. The chunk's render budget pays for it (see `ChunkBudget`).
    pub(crate) fn render_into(&self, json: bool, data: &mut Vec<u8>) -> Result<()> {
        let settings = &self.chunk.settings;
        let needs_tree = settings.record_needs_tree();
        let chunk_budget = &self.chunk.render_budget;
        chunk_budget.render(self.nodes, data, |budget, data| {
            let mut tree = match &self.content {
                RecordContent::Tree(tree) => Cow::Borrowed(tree),
                RecordContent::Template(content) => {
                    if !needs_tree
                        && crate::binxml::compiled::try_render_validated(
                            content,
                            self.chunk,
                            &mut self.chunk.render_caches.borrow_mut(),
                            json,
                            budget,
                            data,
                        )?
                    {
                        return Ok(());
                    }
                    Cow::Owned(content.materialize(&self.chunk.arena, budget)?)
                }
            };
            if needs_tree {
                let arena = &self.chunk.arena;
                settings.add_rendering_info(tree.to_mut(), self.event_record_id, arena);
            }
            render_tree(&tree, settings, json, budget, data)
        })
    }

    /// What `f` gives for the record's tree, built as rendering builds it, within `budget`:
    /// one of the caller's, so that it does not take from what the chunk's records may still
    /// render.
    pub(crate) fn with_tree<T>(
        &self,
        budget: &crate::binxml::compiled::ChunkBudget,
        f: impl FnOnce(&crate::model::ir::IrTree<'_>) -> T,
    ) -> Result<T> {
        budget.render(self.nodes, &mut Vec::new(), |budget, _| {
            Ok(match &self.content {
                RecordContent::Tree(tree) => f(tree),
                RecordContent::Template(content) => {
                    f(&content.materialize(&self.chunk.arena, budget)?)
                }
            })
        })
    }

    pub(crate) fn render_bytes(self, json: bool) -> Result<SerializedEvtxRecord<Vec<u8>>> {
        // Estimate buffer size based on BinXML size
        let mut data = Vec::with_capacity(self.binxml_size as usize * 2);
        self.render_into(json, &mut data)
            .map_err(|e| EvtxError::record(self.event_record_id, e))?;
        Ok(SerializedEvtxRecord {
            event_record_id: self.event_record_id,
            timestamp: self.timestamp,
            filetime: self.filetime,
            data,
            recovered: self.recovered,
        })
    }

    /// Consumes the record and renders it as compact JSON bytes (no UTF-8 validation pass).
    ///
    /// The renderers only emit valid UTF-8; use this in write-to-sink paths where the
    /// `String` type is not needed.
    pub fn into_json_bytes(self) -> Result<SerializedEvtxRecord<Vec<u8>>> {
        self.render_bytes(true)
    }

    /// Consumes the record and renders it as compact JSON (streaming IR renderer).
    pub fn into_json(self) -> Result<SerializedEvtxRecord<String>> {
        self.into_json_bytes()?.into_string_record()
    }

    /// Consumes the record and renders it as XML bytes (no UTF-8 validation pass).
    pub fn into_xml_bytes(self) -> Result<SerializedEvtxRecord<Vec<u8>>> {
        self.render_bytes(false)
    }

    /// Consumes the record and parse it, producing an XML serialized record.
    pub fn into_xml(self) -> Result<SerializedEvtxRecord<String>> {
        self.into_xml_bytes()?.into_string_record()
    }

    /// Parse all `TemplateInstance` substitution arrays from this record, in document order:
    /// each instance is followed by the instances inside its BinXML-typed values. A Windows
    /// event is usually two: the outer one that fills in `System`, then the one in its last
    /// value, the provider's own template, that fills in `EventData` or `UserData`.
    ///
    /// Each has its template's GUID, also when the record refers to a definition stored
    /// earlier in the chunk: it is read from where the instance says the definition is, and is
    /// `None` when that is outside the chunk.
    ///
    /// This is a lightweight scan over the record's BinXML stream that extracts typed substitution
    /// values without building a legacy token vector.
    pub fn template_instances(&self) -> Result<Vec<BinXmlTemplateValues<'a>>> {
        let mut instances = Vec::new();
        let (start, len) = (self.binxml_offset as usize, self.binxml_size as usize);
        collect_template_instances(self.chunk, start, len, 0, &mut instances)?;
        Ok(instances)
    }
}

/// Adds the template instances of the BinXML stream at `chunk.data[start..start + len]` to
/// `instances`, each followed by those of the streams embedded in it.
fn collect_template_instances<'a>(
    chunk: &'a EvtxChunk<'a>,
    start: usize,
    len: usize,
    depth: usize,
    instances: &mut Vec<BinXmlTemplateValues<'a>>,
) -> Result<()> {
    struct Sink<'a, 'o> {
        chunk: &'a EvtxChunk<'a>,
        depth: usize,
        instances: &'o mut Vec<BinXmlTemplateValues<'a>>,
    }

    impl<'a> Sink<'a, '_> {
        /// A BinXML-typed value: a stream of its own.
        fn embedded(&mut self, bytes: &'a [u8]) -> Result<()> {
            // An empty one is an optional value left out.
            if bytes.is_empty() {
                return Ok(());
            }
            let start = binxml_slice_offset_in(self.chunk.data, bytes)? as usize;
            let depth = self.depth + 1;
            collect_template_instances(self.chunk, start, bytes.len(), depth, self.instances)
        }
    }

    impl<'a> TokenSink<'a> for Sink<'a, '_> {
        fn template_instance(&mut self, mut instance: BinXmlTemplateValues<'a>) -> Result<()> {
            // An instance carries the GUID itself only where the definition is inline.
            if instance.template_guid.is_none() {
                let offset = instance.template_def_offset;
                let header = read_template_definition_header_at(self.chunk.data, offset);
                instance.template_guid = header.ok().map(|h| Guid::from_bytes(h.guid));
            }
            let at = self.instances.len();
            self.instances.push(instance);
            for value in 0..self.instances[at].values.len() {
                if let BinXmlValue::BinXmlType(bytes) = self.instances[at].values[value] {
                    self.embedded(bytes)?;
                }
            }
            Ok(())
        }

        fn value(&mut self, value: BinXmlValue<'a>) -> Result<()> {
            match value {
                BinXmlValue::BinXmlType(bytes) => self.embedded(bytes),
                _ => Ok(()),
            }
        }
    }

    // As for rendering the record.
    if depth > MAX_BINXML_NESTING {
        return Err(EvtxError::FailedToCreateRecordModel(
            "BinXML fragments nested too deeply",
        ));
    }
    let mut sink = Sink {
        chunk,
        depth,
        instances,
    };
    let stream = Stream::chunk(chunk, &chunk.arena);
    walk_tokens(stream, start, len, false, &mut sink)
}

#[cfg(test)]
mod validated_content_tests {
    use super::*;
    use crate::binxml::ir::ValidatedValue;
    use crate::binxml::value_variant::BinXmlValue;
    use crate::evtx_parser::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE};
    use crate::{EvtxChunkData, ParserSettings};
    use std::sync::Arc;

    fn first_chunk() -> EvtxChunkData {
        let file = include_bytes!("../samples/security.evtx");
        let chunk = &file[EVTX_FILE_HEADER_SIZE..EVTX_FILE_HEADER_SIZE + EVTX_CHUNK_SIZE];
        EvtxChunkData::new(chunk.to_vec(), false).unwrap()
    }

    #[test]
    fn template_instances_include_the_ones_inside_binxml_values() {
        let mut data = first_chunk();
        let mut chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        // Record 3 is event 4902. Its own template is defined in it, and record 5's (event
        // 4735) was defined by record 4.
        let records: Vec<_> = chunk.iter().take(5).map(|record| record.unwrap()).collect();
        let instances = records[2].template_instances().unwrap();
        let [system, event_data] = &instances[..] else {
            panic!("{instances:?}")
        };
        assert_eq!(system.values.len(), 18);
        assert_eq!(system.values[3], BinXmlValue::UInt16Type(4902));
        assert_eq!(
            event_data.values,
            [
                BinXmlValue::UInt32Type(0),
                BinXmlValue::HexInt64Type(0x35cb0)
            ]
        );

        let guid = |instance: &BinXmlTemplateValues| instance.template_guid.clone().unwrap();
        let later = records[4].template_instances().unwrap();
        assert_eq!(later.len(), 2);
        assert_eq!(guid(&later[0]), guid(system));
        assert_eq!(
            guid(&later[1]),
            guid(&records[3].template_instances().unwrap()[1])
        );
        assert_ne!(guid(&later[1]), guid(event_data));
    }

    #[test]
    fn rendering_uses_validated_values_in_both_paths() {
        for separate in [false, true] {
            let mut data = first_chunk();
            let mut chunk = data
                .parse(Arc::new(
                    ParserSettings::default().separate_json_attributes(separate),
                ))
                .unwrap();
            let mut record = chunk.iter().next().unwrap().unwrap();
            let RecordContent::Template(content) = &mut record.content else {
                panic!("template fixture")
            };
            let value = content
                .root
                .values
                .iter_mut()
                .find(|value| matches!(value, ValidatedValue::Scalar(BinXmlValue::StringType(_))))
                .unwrap();
            // Both JSON formats must use the retained value even if the
            // original record bytes still hold the old value.
            *value = ValidatedValue::Scalar(BinXmlValue::AnsiStringType("validated-substitution"));
            assert!(
                record
                    .clone()
                    .into_json()
                    .unwrap()
                    .data
                    .contains("validated-substitution")
            );
            assert!(
                record
                    .into_xml()
                    .unwrap()
                    .data
                    .contains("validated-substitution")
            );
        }
    }

    #[test]
    fn rendering_reuses_validated_fragments() {
        use crate::binxml::ir::{TemplateContent, TemplateStats, ValidatedInstance};
        use crate::model::ir::{Element, IrArena, IrTree, Name, Node, Placeholder, Text};
        use std::mem::ManuallyDrop;

        let mut data = first_chunk();
        let mut chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        let mut record = chunk.iter().next().unwrap().unwrap();
        let bump = &record.chunk.arena;
        let mut template = IrArena::new_in(bump);
        let mut root = Element::new_in(Name::new("Root"), bump);
        root.push_child(Node::Placeholder(Placeholder {
            id: 0,
            optional: false,
        }));
        let root = template.new_node(root);
        let mut frags = IrArena::new_in(bump);
        let mut child = Element::new_in(Name::new("Child"), bump);
        child.push_child(Node::Text(Text::utf8("validated-fragment")));
        let child = frags.new_node(child);
        // A fragment can hold several elements; all of them render.
        let mut sibling = Element::new_in(Name::new("Sibling"), bump);
        sibling.push_child(Node::Text(Text::utf8("second-root")));
        let sibling = frags.new_node(sibling);
        let template = &*bump.alloc(IrTree::new(template, root));
        record.content = RecordContent::Template(TemplateContent {
            root: ValidatedInstance {
                offset: u32::MAX,
                stats: TemplateStats::of(template).unwrap(),
                template,
                has_arrays: false,
                has_templates: false,
                has_fragments: true,
                values: vec![ValidatedValue::Fragment(
                    bump.alloc_slice_copy(&[child, sibling]),
                )],
            },
            nested: Vec::new(),
            frags: ManuallyDrop::new(frags),
        });
        // This content has no corresponding wire bytes. XML uses the compiled
        // fragment path; JSON's generic-fragment fallback materializes it.
        let xml = record.clone().into_xml().unwrap().data;
        assert!(xml.contains("validated-fragment") && xml.contains("second-root"));
        let json = record.into_json().unwrap().data;
        assert!(json.contains("validated-fragment") && json.contains("second-root"));
    }

    #[test]
    fn repeated_array_slots_fall_back_in_both_formats() {
        use crate::binxml::compiled::{
            Budget, JsonProgram, RenderCaches, TemplateProgram, XmlProgram, try_render_validated,
        };
        use crate::binxml::ir::{TemplateContent, TemplateStats, ValidatedInstance};
        use crate::model::ir::{Attr, Element, IrArena, IrTree, IrVec, Name, Node, Placeholder};
        use crate::utils::Utf16LeSlice;
        use std::mem::ManuallyDrop;

        let mut data = first_chunk();
        let chunk = data
            .parse(Arc::new(ParserSettings::default().indent(false)))
            .unwrap();
        let bump = &chunk.arena;
        let mut arena = IrArena::new_in(bump);
        let mut root = Element::new_in(Name::new("EventData"), bump);
        let slot = Node::Placeholder(Placeholder {
            id: 0,
            optional: false,
        });
        // The same array is used in an attribute, ordinary text, and a Data
        // expansion site. Every occurrence must expand, not become "x,y": the
        // compiled lanes don't take templates that use a value twice.
        for name in ["Sub", "Other", "Data"] {
            let mut element = Element::new_in(Name::new(name), bump);
            if name == "Sub" {
                let mut value = IrVec::new_in(bump);
                value.push(slot.clone());
                element.attrs.push(Attr {
                    name: Name::new("a"),
                    value,
                });
            } else {
                element.push_child(slot.clone());
            }
            root.push_child(Node::Element(arena.new_node(element)));
        }
        let root = arena.new_node(root);
        let items =
            bump.alloc_slice_copy(&[Utf16LeSlice::new(b"x\0", 1), Utf16LeSlice::new(b"y\0", 1)]);
        let template = &*bump.alloc(IrTree::new(arena, root));
        let content = TemplateContent {
            root: ValidatedInstance {
                offset: u32::MAX,
                stats: TemplateStats::of(template).unwrap(),
                template,
                has_arrays: true,
                has_templates: false,
                has_fragments: false,
                values: vec![ValidatedValue::Scalar(BinXmlValue::StringArrayType(items))],
            },
            nested: Vec::new(),
            frags: ManuallyDrop::new(IrArena::new_in(bump)),
        };
        let tree = content.materialize(bump, &Budget::new(0)).unwrap();
        let mut caches = RenderCaches::default();
        let compiled = [false, true].map(|json| {
            let mut output = b"prefix".to_vec();
            let budget = Budget::new(output.len());
            let compiled =
                try_render_validated(&content, &chunk, &mut caches, json, &budget, &mut output)
                    .unwrap();
            if !compiled {
                assert_eq!(output, b"prefix", "partial output must be rolled back");
                let mut materialized = Vec::new();
                let budget = Budget::new(0);
                if json {
                    JsonProgram::render_tree(&tree, &chunk.settings, &budget, &mut materialized)
                        .unwrap();
                } else {
                    XmlProgram::render_tree(&tree, &chunk.settings, &budget, &mut materialized)
                        .unwrap();
                }
                assert!(!String::from_utf8(materialized).unwrap().contains("x,y"));
            }
            compiled
        });
        assert_eq!(compiled, [false, false], "XML and JSON must materialize");
    }

    #[test]
    fn retained_records_render_after_other_records_and_in_both_formats() {
        let mut data = first_chunk();
        let mut chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        let records: Vec<_> = chunk.iter().take(12).map(Result::unwrap).collect();
        let expected: Vec<_> = records
            .iter()
            .map(|record| {
                (
                    record.clone().into_json().unwrap().data,
                    record.clone().into_xml().unwrap().data,
                )
            })
            .collect();
        for (record, (json, xml)) in records.into_iter().zip(expected).rev() {
            assert_eq!(record.clone().into_xml().unwrap().data, xml);
            assert_eq!(record.into_json().unwrap().data, json);
        }
    }

    #[test]
    fn invalid_substitution_fails_before_record_is_yielded() {
        let mut data = first_chunk();
        let mut payload = vec![0x0c, 0];
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.extend_from_slice(&u32::MAX.to_le_bytes()); // unused definition
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&[3, 0, 0x01, 0]); // UTF-16 string descriptor
        payload.extend_from_slice(b"x\0\0"); // an odd number of bytes
        let size = (24 + payload.len() + 4) as u32;
        data.data[512 + 4..512 + 8].copy_from_slice(&size.to_le_bytes());
        data.data[512 + 24..512 + 24 + payload.len()].copy_from_slice(&payload);
        let mut chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        let error = chunk.iter().next().unwrap().unwrap_err();
        let EvtxError::FailedToParseRecord { source, .. } = error else {
            panic!("{error:?}")
        };
        assert!(matches!(
            *source,
            EvtxError::DeserializationError(DeserializationError::Io(ref e))
                if e.kind() == std::io::ErrorKind::InvalidData
        ));
    }
}
