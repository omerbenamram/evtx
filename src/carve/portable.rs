//! BinXML taken out of the chunk it was written in, and written into another.
//!
//! A record's BinXML refers to its chunk by offset: to the names in the chunk's string table,
//! and to the template definition that its template instance fills in. [`Tok`] is that BinXML
//! with every name read and every template found: nothing in it refers to a chunk. The parse
//! functions read it from a chunk, from the bytes of a chunk that is gone (see
//! [`Space::Loose`]) or from a WEVT template, and [`ChunkWriter`] writes it into a chunk of its
//! own, as Windows writes a chunk: each template defined in the first record that uses it, each
//! name in the first place that uses it.

use std::collections::HashMap;

use bumpalo::Bump;

use crate::binxml::ir::MAX_BINXML_NESTING;
use crate::binxml::name::is_xml_name;
use crate::binxml::value_variant::BinXmlValue;
use crate::checksum_ieee;
use crate::evtx_chunk::EVTX_CHUNK_HEADER_SIZE;
use crate::evtx_parser::EVTX_CHUNK_SIZE;
use crate::evtx_record::EVTX_RECORD_MAGIC;
use crate::utils::bytes;

/// Why BinXML could not be read. Only logged: the caller tries the next source.
pub(super) type Fail = &'static str;

/// A name as UTF-16 code units.
pub(super) type Name = Box<[u16]>;

/// One BinXML token, with its names read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Tok {
    /// Bytes written as they are: a value, a fragment header, CDATA, a character reference,
    /// processing instruction data, the end of the stream.
    Raw(Vec<u8>),
    /// An element start (`0x01`, or `0x41` with attributes), with its dependency ID bytes in a
    /// template definition.
    Open {
        token: u8,
        dependency: Option<[u8; 2]>,
        name: Name,
    },
    /// The end of an element start tag (`0x02`).
    CloseStart,
    /// The end of an empty element (`0x03`).
    CloseEmpty,
    /// An element end (`0x04`).
    CloseElement,
    /// An attribute, entity reference or processing instruction target: its token and name.
    Named { token: u8, name: Name },
    /// A substitution in a template definition (`0x0d`, or `0x0e` when optional).
    Substitution {
        token: u8,
        index: u16,
        value_type: u8,
    },
    /// A template instance, in a record or a BinXML value.
    Instance(Box<Instance>),
}

/// A template instance whose template has been found.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Instance {
    /// The byte after the token, which nothing reads.
    pub(super) unknown: u8,
    pub(super) template_id: u32,
    /// The template's index in the caller's list.
    pub(super) template: usize,
    pub(super) values: Vec<Value>,
}

/// A substitution value of a template instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Value {
    pub(super) value_type: u8,
    /// The descriptor's last byte.
    pub(super) padding: u8,
    pub(super) data: ValueData,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum ValueData {
    Bytes(Vec<u8>),
    /// A BinXML value, which can hold names and template instances of its own.
    BinXml(Vec<Tok>),
}

/// A template definition with its names read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Template {
    pub(super) guid: [u8; 16],
    pub(super) body: Vec<Tok>,
}

impl Template {
    /// Whether a template instance whose values have these types can fill it in: each
    /// substitution has a value, of its type or empty (`NullType`). A `SizeT` substitution
    /// takes the pointer-sized `HexInt32` or `HexInt64` values that Windows writes for it: the
    /// sample logs hold 26,316 such values, and no other pair of types that differ.
    pub(super) fn fits(&self, value_types: &[u8]) -> bool {
        const SIZE_T: u8 = 0x10;
        const HEX_INT32: u8 = 0x14;
        const HEX_INT64: u8 = 0x15;
        let takes = |wanted: u8, found: u8| {
            let array = wanted & 0x80;
            found == wanted
                || found == 0
                || (wanted & 0x7f == SIZE_T
                    && (found == HEX_INT32 | array || found == HEX_INT64 | array))
        };
        self.body.iter().all(|tok| match *tok {
            Tok::Substitution {
                index, value_type, ..
            } => value_types
                .get(usize::from(index))
                .is_some_and(|&found| takes(value_type, found)),
            _ => true,
        })
    }
}

/// Where BinXML is read from, which says how its names and template definitions are found.
#[derive(Clone, Copy)]
pub(super) enum Space<'a> {
    /// A chunk, or 64 KiB of the source where a chunk was: offsets are into these bytes. A
    /// name or template definition that follows its reference is where the reference says it
    /// is; any other is read where the offset points.
    Chunk(&'a [u8]),
    /// The bytes of a record whose chunk is gone, and its position in it with it. A name or
    /// template definition that follows its reference is still read, when it checks out; one
    /// elsewhere in the chunk can't be.
    Loose(&'a [u8]),
    /// A WEVT template (provider resources), whose names are all inline, without the string
    /// table's link.
    #[cfg_attr(not(feature = "wevt_templates"), allow(dead_code))]
    Wevt(&'a [u8]),
}

impl<'a> Space<'a> {
    fn bytes(self) -> &'a [u8] {
        match self {
            Space::Chunk(bytes) | Space::Loose(bytes) | Space::Wevt(bytes) => bytes,
        }
    }
}

/// Finds the templates that template instances name.
pub(super) trait Templates {
    /// The index of the template for the instance that `request` describes.
    fn find(&mut self, request: &Request<'_>) -> usize;
}

/// What is known of the template of one template instance.
pub(super) struct Request<'a> {
    pub(super) space: Space<'a>,
    pub(super) template_id: u32,
    pub(super) def_offset: u32,
    /// The instance's own definition: its GUID and its body, when it has one.
    pub(super) inline: Option<([u8; 16], std::ops::Range<usize>)>,
    pub(super) value_types: &'a [u8],
}

/// A little-endian reader that fails instead of reading past its end.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Fail> {
        let end = self.pos.checked_add(n).filter(|&end| end <= self.end);
        let end = end.ok_or("BinXML ends early")?;
        let bytes = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }
    fn u8(&mut self) -> Result<u8, Fail> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Fail> {
        Ok(u16::from_le_bytes(bytes::le(self.take(2)?)))
    }
    fn u32(&mut self) -> Result<u32, Fail> {
        Ok(u32::from_le_bytes(bytes::le(self.take(4)?)))
    }
}

/// The hash a name's entry stores: Windows' (and WEVT templates') 65599 string hash, cut to
/// 16 bits.
pub(super) fn name_hash(name: &[u16]) -> u16 {
    let hash = name.iter().fold(0u32, |hash, &unit| {
        hash.wrapping_mul(65599).wrapping_add(u32::from(unit))
    });
    hash as u16
}

/// The name in the string table entry at `at` (its link, hash, count, characters and NUL),
/// and where the entry ends, if it checks out: its hash is that of its name, it ends in a NUL,
/// and the name is an XML name.
fn chunk_name_entry(bytes: &[u8], at: usize) -> Result<(Name, usize), Fail> {
    let mut reader = Reader {
        bytes,
        pos: at,
        end: bytes.len(),
    };
    let _next = reader.u32()?;
    let hash = reader.u16()?;
    finish_name(&mut reader, hash)
}

/// The count, characters and NUL of a name whose hash has been read.
fn finish_name(reader: &mut Reader<'_>, hash: u16) -> Result<(Name, usize), Fail> {
    let count = reader.u16()?;
    let units: Name = reader
        .take(usize::from(count) * 2)?
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect();
    if reader.u16()? != 0 {
        return Err("name without its NUL");
    }
    if name_hash(&units) != hash {
        return Err("name hash mismatch");
    }
    let valid = String::from_utf16(&units).is_ok_and(|name| is_xml_name(&name));
    if !valid {
        return Err("not an XML name");
    }
    Ok((units, reader.pos))
}

/// Reads a name reference and the name it refers to.
fn read_name(space: Space<'_>, reader: &mut Reader<'_>) -> Result<Name, Fail> {
    if let Space::Wevt(_) = space {
        let hash = reader.u16()?;
        return finish_name(reader, hash).map(|(name, _)| name);
    }
    let offset = reader.u32()? as usize;
    let here = reader.pos;
    let inline = match space {
        Space::Chunk(_) => offset == here,
        // Without the chunk, a name that follows its reference is all there is to read.
        _ => true,
    };
    if inline {
        let (name, end) = chunk_name_entry(reader.bytes, here)?;
        if end > reader.end {
            return Err("name past the end of its stream");
        }
        reader.pos = end;
        return Ok(name);
    }
    chunk_name_entry(reader.bytes, offset).map(|(name, _)| name)
}

/// Whether a template instance's definition follows it: where `def_offset` says, in a chunk;
/// elsewhere, when a definition header there has the GUID that the instance's template ID
/// starts.
fn has_inline_definition(space: Space<'_>, at: usize, template_id: u32, def_offset: u32) -> bool {
    match space {
        Space::Chunk(_) => def_offset as usize == at,
        _ => bytes::read_u32_le(space.bytes(), at + 4) == Some(template_id),
    }
}

/// Reads the tokens of the BinXML at `start..end` of `space`. A template definition
/// (`definition`) has dependency IDs on its element starts and can't hold an instance.
pub(super) fn read_stream(
    space: Space<'_>,
    start: usize,
    end: usize,
    definition: bool,
    templates: &mut dyn Templates,
    depth: usize,
) -> Result<Vec<Tok>, Fail> {
    if depth > MAX_BINXML_NESTING {
        return Err("BinXML nested too deep");
    }
    let bytes = space.bytes();
    if start > end || end > bytes.len() {
        return Err("BinXML out of bounds");
    }
    let mut reader = Reader {
        bytes,
        pos: start,
        end,
    };
    let bump = Bump::new();
    let mut toks = Vec::new();
    while reader.pos < end {
        let token_at = reader.pos;
        let token = reader.u8()?;
        let tok = match token {
            0x00 => {
                toks.push(Tok::Raw(vec![0]));
                break;
            }
            0x01 | 0x41 => {
                let dependency = if definition {
                    Some(bytes::le(reader.take(2)?))
                } else {
                    None
                };
                let _data_size = reader.u32()?;
                let name = read_name(space, &mut reader)?;
                if token == 0x41 {
                    let _attribute_list_size = reader.u32()?;
                }
                Tok::Open {
                    token,
                    dependency,
                    name,
                }
            }
            0x02 => Tok::CloseStart,
            0x03 => Tok::CloseEmpty,
            0x04 => Tok::CloseElement,
            0x05 | 0x45 => {
                let value_type = reader.u8()?;
                // A BinXML value in a value token would need its own reading; Windows writes
                // none.
                if value_type == 0x21 || value_type & 0x80 != 0 && value_type != 0x81 {
                    return Err("unsupported value token");
                }
                let mut cursor = crate::utils::ByteCursor::with_pos(&bytes[..end], token_at + 1)
                    .map_err(|_| "value out of bounds")?;
                BinXmlValue::from_binxml_cursor_in(
                    &mut cursor,
                    None,
                    encoding_rs::WINDOWS_1252,
                    &bump,
                )
                .map_err(|_| "unreadable value")?;
                reader.pos = cursor.pos();
                Tok::Raw(bytes[token_at..reader.pos].to_vec())
            }
            0x06 | 0x46 | 0x09 | 0x49 | 0x0a => Tok::Named {
                token,
                name: read_name(space, &mut reader)?,
            },
            0x0b | 0x07 | 0x47 => {
                let count = reader.u16()?;
                reader.take(usize::from(count) * 2)?;
                Tok::Raw(bytes[token_at..reader.pos].to_vec())
            }
            0x08 | 0x48 => {
                reader.take(2)?;
                Tok::Raw(bytes[token_at..reader.pos].to_vec())
            }
            0x0d | 0x0e => {
                let index = reader.u16()?;
                let value_type = reader.u8()?;
                if crate::binxml::value_variant::BinXmlValueType::from_u8(value_type).is_none() {
                    return Err("unknown substitution type");
                }
                Tok::Substitution {
                    token,
                    index,
                    value_type,
                }
            }
            0x0f => {
                reader.take(3)?;
                Tok::Raw(bytes[token_at..reader.pos].to_vec())
            }
            0x0c if !definition => Tok::Instance(Box::new(read_instance(
                space,
                &mut reader,
                templates,
                depth,
            )?)),
            _ => return Err("unknown token"),
        };
        toks.push(tok);
    }
    Ok(toks)
}

/// The parts of a template instance (after its token) that say how long it is.
pub(super) struct InstanceLayout {
    pub(super) unknown: u8,
    pub(super) template_id: u32,
    pub(super) def_offset: u32,
    /// Where the definition offset field ends.
    pub(super) at: usize,
    /// The instance's own definition: where its header starts, its GUID and its body.
    pub(super) inline: Option<(usize, [u8; 16], std::ops::Range<usize>)>,
    /// Each value's descriptor: size, type and last byte.
    pub(super) descriptors: Vec<(u16, u8, u8)>,
    /// Where the values start.
    pub(super) values_at: usize,
    /// Where they end.
    pub(super) end: usize,
}

/// Reads the layout of the template instance whose token is just before `pos`, ending by
/// `end`.
pub(super) fn instance_layout(
    space: Space<'_>,
    pos: usize,
    end: usize,
) -> Result<InstanceLayout, Fail> {
    let mut reader = Reader {
        bytes: space.bytes(),
        pos,
        end,
    };
    let unknown = reader.u8()?;
    let template_id = reader.u32()?;
    let def_offset = reader.u32()?;
    let at = reader.pos;
    let mut inline = None;
    if has_inline_definition(space, at, template_id, def_offset) {
        let _next = reader.u32()?;
        let guid: [u8; 16] = bytes::le(reader.take(16)?);
        let size = reader.u32()? as usize;
        let body_start = reader.pos;
        reader.take(size)?;
        inline = Some((at, guid, body_start..reader.pos));
    }
    let count = reader.u32()? as usize;
    if count.saturating_mul(4) > end.saturating_sub(reader.pos) {
        return Err("more values than bytes");
    }
    let mut descriptors = Vec::with_capacity(count);
    let mut total = 0usize;
    for _ in 0..count {
        let size = reader.u16()?;
        let value_type = reader.u8()?;
        let padding = reader.u8()?;
        total += usize::from(size);
        descriptors.push((size, value_type, padding));
    }
    let values_at = reader.pos;
    reader.take(total)?;
    Ok(InstanceLayout {
        unknown,
        template_id,
        def_offset,
        at,
        inline,
        descriptors,
        values_at,
        end: reader.pos,
    })
}

fn read_instance(
    space: Space<'_>,
    reader: &mut Reader<'_>,
    templates: &mut dyn Templates,
    depth: usize,
) -> Result<Instance, Fail> {
    let layout = instance_layout(space, reader.pos, reader.end)?;
    reader.pos = layout.end;
    let bytes = space.bytes();
    let value_types: Vec<u8> = layout.descriptors.iter().map(|d| d.1).collect();
    let template = templates.find(&Request {
        space,
        template_id: layout.template_id,
        def_offset: layout.def_offset,
        inline: layout
            .inline
            .as_ref()
            .map(|(_, guid, body)| (*guid, body.clone())),
        value_types: &value_types,
    });
    let mut values = Vec::with_capacity(layout.descriptors.len());
    let mut at = layout.values_at;
    for &(size, value_type, padding) in &layout.descriptors {
        let range = at..at + usize::from(size);
        at = range.end;
        let data = if value_type == 0x21 && size > 0 {
            // A BinXML value whose names can't be read is kept as its bytes: the parser then
            // reads it as it would have, and fails on that value alone.
            match read_stream(space, range.start, range.end, false, templates, depth + 1) {
                Ok(toks) => ValueData::BinXml(toks),
                Err(err) => {
                    log::debug!("carving: a BinXML value kept as it is: {err}");
                    ValueData::Bytes(bytes[range].to_vec())
                }
            }
        } else {
            ValueData::Bytes(bytes[range].to_vec())
        };
        values.push(Value {
            value_type,
            padding,
            data,
        });
    }
    Ok(Instance {
        unknown: layout.unknown,
        template_id: layout.template_id,
        template,
        values,
    })
}

/// Reads the template definition at `def_offset` of a chunk (or of the bytes where one was).
pub(super) fn read_chunk_template(chunk: &[u8], def_offset: u32) -> Result<Template, Fail> {
    let at = def_offset as usize;
    if at < EVTX_CHUNK_HEADER_SIZE {
        return Err("definition inside the chunk header");
    }
    let mut reader = Reader {
        bytes: chunk,
        pos: at,
        end: chunk.len(),
    };
    let _next = reader.u32()?;
    let guid = bytes::le(reader.take(16)?);
    let size = reader.u32()? as usize;
    let start = reader.pos;
    reader.take(size)?;
    let body = read_definition_body(Space::Chunk(chunk), start, start + size)?;
    Ok(Template { guid, body })
}

/// Reads a template definition's body, which holds no instances.
pub(super) fn read_definition_body(
    space: Space<'_>,
    start: usize,
    end: usize,
) -> Result<Vec<Tok>, Fail> {
    struct NoInstances;
    impl Templates for NoInstances {
        fn find(&mut self, _: &Request<'_>) -> usize {
            unreachable!("a template definition is read without instances")
        }
    }
    let body = read_stream(space, start, end, true, &mut NoInstances, 0)?;
    if !body.iter().any(|tok| matches!(tok, Tok::Open { .. })) {
        return Err("a template without an element");
    }
    Ok(body)
}

/// The name of a value type, for the template made up for a record whose template is lost.
pub(super) fn value_type_name(value_type: u8) -> String {
    let base = match value_type & 0x7f {
        0x00 => "Null",
        0x01 => "UnicodeString",
        0x02 => "AnsiString",
        0x03 => "Int8",
        0x04 => "UInt8",
        0x05 => "Int16",
        0x06 => "UInt16",
        0x07 => "Int32",
        0x08 => "UInt32",
        0x09 => "Int64",
        0x0a => "UInt64",
        0x0b => "Float",
        0x0c => "Double",
        0x0d => "Boolean",
        0x0e => "Binary",
        0x0f => "Guid",
        0x10 => "SizeT",
        0x11 => "FileTime",
        0x12 => "SysTime",
        0x13 => "Sid",
        0x14 => "HexInt32",
        0x15 => "HexInt64",
        0x20 => "EvtHandle",
        0x21 => "BinXml",
        0x23 => "EvtXml",
        _ => "Unknown",
    };
    if value_type & 0x80 != 0 {
        format!("{base}Array")
    } else {
        base.to_string()
    }
}

/// The element and attribute names of the made-up template.
pub(super) const MADE_UP_ROOT: &str = "Event";
pub(super) const MADE_UP_ELEMENT: &str = "UnknownTemplate";
pub(super) const MADE_UP_ID_ATTRIBUTE: &str = "TemplateId";
pub(super) const MADE_UP_TYPE_ATTRIBUTE: &str = "Type";
pub(super) const MADE_UP_VALUE_PREFIX: &str = "Value";

/// A template for a record whose template is found nowhere, so that its values still come
/// out: `<Event><UnknownTemplate TemplateId="0x…"><Value0 Type="UInt16">…</Value0>…`, one
/// element for each value, in order, with its type. Its GUID starts with the template ID, as
/// the lost template's does, and is zeros after that.
pub(super) fn made_up_template(template_id: u32, value_types: &[u8]) -> Template {
    fn name(text: &str) -> Name {
        text.encode_utf16().collect()
    }
    fn text(value: &str) -> Tok {
        let units: Vec<u16> = value.encode_utf16().collect();
        let mut raw = vec![0x05, 0x01];
        raw.extend_from_slice(&(units.len() as u16).to_le_bytes());
        raw.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        Tok::Raw(raw)
    }
    fn open(name_text: &str, attributes: bool) -> Tok {
        Tok::Open {
            token: if attributes { 0x41 } else { 0x01 },
            dependency: Some([0xff, 0xff]),
            name: name(name_text),
        }
    }
    let mut body = vec![
        Tok::Raw(vec![0x0f, 0x01, 0x01, 0x00]),
        open(MADE_UP_ROOT, false),
        Tok::CloseStart,
        open(MADE_UP_ELEMENT, true),
        Tok::Named {
            token: 0x06,
            name: name(MADE_UP_ID_ATTRIBUTE),
        },
        text(&format!("{template_id:#010x}")),
        Tok::CloseStart,
    ];
    for (index, &value_type) in value_types.iter().enumerate() {
        body.extend([
            open(&format!("{MADE_UP_VALUE_PREFIX}{index}"), true),
            Tok::Named {
                token: 0x06,
                name: name(MADE_UP_TYPE_ATTRIBUTE),
            },
            text(&value_type_name(value_type)),
            Tok::CloseStart,
            Tok::Substitution {
                token: 0x0d,
                index: index as u16,
                value_type,
            },
            Tok::CloseElement,
        ]);
    }
    body.extend([Tok::CloseElement, Tok::CloseElement, Tok::Raw(vec![0x00])]);
    let mut guid = [0u8; 16];
    guid[..4].copy_from_slice(&template_id.to_le_bytes());
    Template { guid, body }
}

/// A record to write: its header fields and its BinXML.
pub(super) struct RecordToWrite<'t> {
    pub(super) event_record_id: u64,
    pub(super) filetime: u64,
    pub(super) body: &'t [Tok],
}

/// Writes records into chunks of their own.
pub(super) struct ChunkWriter {
    data: Vec<u8>,
    /// Where the next record goes.
    pos: usize,
    /// Where the last record starts.
    last_record: usize,
    records: u64,
    ids: std::collections::HashSet<u64>,
    /// The names written, and where.
    names: HashMap<Name, u32>,
    /// The first name entry of each of the string table's 64 buckets.
    buckets: [u32; 64],
    /// The templates defined, by index, and where.
    templates: HashMap<usize, u32>,
}

/// What a record added to a chunk, to take back if it doesn't fit.
#[derive(Default)]
struct Added {
    names: Vec<(Name, u32)>,
    templates: Vec<(usize, u32)>,
}

impl ChunkWriter {
    pub(super) fn new() -> Self {
        ChunkWriter {
            data: vec![0; EVTX_CHUNK_SIZE],
            pos: EVTX_CHUNK_HEADER_SIZE,
            last_record: EVTX_CHUNK_HEADER_SIZE,
            records: 0,
            ids: Default::default(),
            names: HashMap::new(),
            buckets: [0; 64],
            templates: HashMap::new(),
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.records == 0
    }

    /// Writes `record`, if it fits. A record whose ID is in the chunk already doesn't: the
    /// parser stops at the first record that has the chunk's last ID.
    pub(super) fn add(&mut self, record: &RecordToWrite<'_>, templates: &[Template]) -> bool {
        if self.ids.contains(&record.event_record_id) {
            return false;
        }
        let start = self.pos;
        let mut out = Out {
            data: &mut self.data,
            pos: start,
            names: &self.names,
            templates: &self.templates,
            added: Added::default(),
        };
        let written = out.record(record, templates);
        let added = out.added;
        let end = out.pos;
        if written.is_err() {
            // What it wrote is past the free space: the parser doesn't read it.
            self.data[start..].fill(0);
            return false;
        }
        for (name, offset) in added.names {
            // Link the entry into its bucket of the string table.
            let bucket = usize::from(name_hash(&name)) % 64;
            let entry = offset as usize;
            self.data[entry..entry + 4].copy_from_slice(&self.buckets[bucket].to_le_bytes());
            self.buckets[bucket] = offset;
            self.names.insert(name, offset);
        }
        self.templates.extend(added.templates);
        self.ids.insert(record.event_record_id);
        self.last_record = start;
        self.pos = end;
        self.records += 1;
        true
    }

    /// The chunk, with a header for the records written. Its header names an ID range that
    /// is reversed (first above last), with a last ID that none of its records has, so that
    /// the parser neither starts a log at it nor stops before its free space.
    pub(super) fn finish(mut self) -> Vec<u8> {
        let mut last_id = u64::MAX - 1;
        while self.ids.contains(&last_id) {
            last_id -= 1;
        }
        let data = &mut self.data;
        data[..8].copy_from_slice(b"ElfChnk\0");
        data[8..16].copy_from_slice(&1u64.to_le_bytes());
        data[16..24].copy_from_slice(&self.records.to_le_bytes());
        data[24..32].copy_from_slice(&(last_id + 1).to_le_bytes());
        data[32..40].copy_from_slice(&last_id.to_le_bytes());
        data[40..44].copy_from_slice(&128u32.to_le_bytes());
        data[44..48].copy_from_slice(&(self.last_record as u32).to_le_bytes());
        data[48..52].copy_from_slice(&(self.pos as u32).to_le_bytes());
        let events = checksum_ieee(&data[EVTX_CHUNK_HEADER_SIZE..self.pos]);
        data[52..56].copy_from_slice(&events.to_le_bytes());
        for (i, offset) in self.buckets.iter().enumerate() {
            data[128 + i * 4..132 + i * 4].copy_from_slice(&offset.to_le_bytes());
        }
        let header = crate::evtx_chunk::chunk_header_crc(data);
        data[124..128].copy_from_slice(&header.to_le_bytes());
        self.data
    }
}

/// A record being written into a chunk.
struct Out<'w> {
    data: &'w mut Vec<u8>,
    pos: usize,
    names: &'w HashMap<Name, u32>,
    templates: &'w HashMap<usize, u32>,
    added: Added,
}

/// The record does not fit in the chunk.
struct Full;

impl Out<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), Full> {
        let end = self.pos + bytes.len();
        if end > self.data.len() {
            return Err(Full);
        }
        self.data[self.pos..end].copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }

    fn patch_u32(&mut self, at: usize, value: u32) {
        self.data[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn record(&mut self, record: &RecordToWrite<'_>, templates: &[Template]) -> Result<(), Full> {
        let start = self.pos;
        self.put(EVTX_RECORD_MAGIC)?;
        self.put(&[0; 4])?;
        self.put(&record.event_record_id.to_le_bytes())?;
        self.put(&record.filetime.to_le_bytes())?;
        self.stream(record.body, templates)?;
        let size = (self.pos + 4 - start) as u32;
        self.put(&size.to_le_bytes())?;
        self.patch_u32(start + 4, size);
        Ok(())
    }

    fn name(&mut self, name: &Name) -> Result<(), Full> {
        let known = self.names.get(name).copied().or_else(|| {
            let added = self.added.names.iter().find(|(added, _)| added == name);
            added.map(|(_, offset)| *offset)
        });
        if let Some(offset) = known {
            return self.put(&offset.to_le_bytes());
        }
        // The name follows its reference: its entry's link, hash, count, characters, NUL.
        let offset = (self.pos + 4) as u32;
        self.put(&offset.to_le_bytes())?;
        self.put(&[0; 4])?;
        self.put(&name_hash(name).to_le_bytes())?;
        self.put(&(name.len() as u16).to_le_bytes())?;
        for unit in name.iter() {
            self.put(&unit.to_le_bytes())?;
        }
        self.put(&[0, 0])?;
        self.added.names.push((name.clone(), offset));
        Ok(())
    }

    /// Writes tokens, with the sizes of their elements and attribute lists.
    fn stream(&mut self, toks: &[Tok], templates: &[Template]) -> Result<(), Full> {
        // Where each open element's data size field is, and its attribute list size field.
        let mut open: Vec<(usize, Option<usize>)> = Vec::new();
        for tok in toks {
            match tok {
                Tok::Raw(bytes) => self.put(bytes)?,
                Tok::Open {
                    token,
                    dependency,
                    name,
                } => {
                    self.put(&[*token])?;
                    if let Some(dependency) = dependency {
                        self.put(dependency)?;
                    }
                    let size_at = self.pos;
                    self.put(&[0; 4])?;
                    self.name(name)?;
                    let attributes_at = if *token & 0x40 != 0 {
                        let at = self.pos;
                        self.put(&[0; 4])?;
                        Some(at)
                    } else {
                        None
                    };
                    open.push((size_at, attributes_at));
                }
                Tok::CloseStart => {
                    self.end_attributes(&mut open);
                    self.put(&[0x02])?;
                }
                Tok::CloseEmpty => {
                    self.end_attributes(&mut open);
                    self.put(&[0x03])?;
                    self.end_element(&mut open);
                }
                Tok::CloseElement => {
                    self.put(&[0x04])?;
                    self.end_element(&mut open);
                }
                Tok::Named { token, name } => {
                    self.put(&[*token])?;
                    self.name(name)?;
                }
                Tok::Substitution {
                    token,
                    index,
                    value_type,
                } => {
                    self.put(&[*token])?;
                    self.put(&index.to_le_bytes())?;
                    self.put(&[*value_type])?;
                }
                Tok::Instance(instance) => self.instance(instance, templates)?,
            }
        }
        Ok(())
    }

    /// The attribute list of the innermost open element ends here.
    fn end_attributes(&mut self, open: &mut [(usize, Option<usize>)]) {
        if let Some((_, attributes)) = open.last_mut()
            && let Some(at) = attributes.take()
        {
            let size = (self.pos - at - 4) as u32;
            self.patch_u32(at, size);
        }
    }

    /// The innermost open element ends here.
    fn end_element(&mut self, open: &mut Vec<(usize, Option<usize>)>) {
        if let Some((at, _)) = open.pop() {
            let size = (self.pos - at - 4) as u32;
            self.patch_u32(at, size);
        }
    }

    fn instance(&mut self, instance: &Instance, templates: &[Template]) -> Result<(), Full> {
        self.put(&[0x0c, instance.unknown])?;
        self.put(&instance.template_id.to_le_bytes())?;
        let known = self.templates.get(&instance.template).copied().or_else(|| {
            let added = self.added.templates.iter();
            added
                .clone()
                .find(|(index, _)| *index == instance.template)
                .map(|(_, offset)| *offset)
        });
        match known {
            Some(offset) => self.put(&offset.to_le_bytes())?,
            None => {
                // The definition follows the instance, as in the first record that uses it.
                let offset = (self.pos + 4) as u32;
                self.put(&offset.to_le_bytes())?;
                let template = &templates[instance.template];
                self.put(&[0; 4])?;
                self.put(&template.guid)?;
                let size_at = self.pos;
                self.put(&[0; 4])?;
                self.stream(&template.body, templates)?;
                let size = (self.pos - size_at - 4) as u32;
                self.patch_u32(size_at, size);
                self.added.templates.push((instance.template, offset));
            }
        }
        self.put(&(instance.values.len() as u32).to_le_bytes())?;
        let descriptors = self.pos;
        for value in &instance.values {
            self.put(&[0, 0, value.value_type, value.padding])?;
        }
        for (i, value) in instance.values.iter().enumerate() {
            let start = self.pos;
            match &value.data {
                ValueData::Bytes(bytes) => self.put(bytes)?,
                ValueData::BinXml(toks) => self.stream(toks, templates)?,
            }
            // A value that grew past what a descriptor can say doesn't fit anywhere.
            let size = u16::try_from(self.pos - start).map_err(|_| Full)?;
            let at = descriptors + i * 4;
            self.data[at..at + 2].copy_from_slice(&size.to_le_bytes());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evtx_parser::EVTX_FILE_HEADER_SIZE;

    /// The template definitions of the sample logs' chunks: chunk and offset.
    fn sample_templates(mut f: impl FnMut(&[u8], u32)) {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/samples");
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "evtx") {
                continue;
            }
            let log = std::fs::read(&path).unwrap();
            let chunks = log.get(EVTX_FILE_HEADER_SIZE..).unwrap_or_default();
            for chunk in chunks.chunks_exact(EVTX_CHUNK_SIZE) {
                if !chunk.starts_with(b"ElfChnk\0") {
                    continue;
                }
                let mut seen = std::collections::HashSet::new();
                for bucket in 0..32 {
                    let mut offset = bytes::read_u32_le(chunk, 384 + bucket * 4).unwrap();
                    while offset as usize >= EVTX_CHUNK_HEADER_SIZE
                        && offset as usize + 24 <= chunk.len()
                        && seen.insert(offset)
                    {
                        f(chunk, offset);
                        offset = bytes::read_u32_le(chunk, offset as usize).unwrap();
                    }
                }
            }
        }
    }

    #[test]
    fn a_template_written_where_it_was_is_the_same_bytes() {
        // A definition whose names are all its own, written at its own offset, comes out as
        // Windows wrote it: element and attribute list sizes, name entries and all.
        let (mut same, mut read) = (0, 0);
        sample_templates(|chunk, offset| {
            let Ok(template) = read_chunk_template(chunk, offset) else {
                return;
            };
            read += 1;
            let start = offset as usize + 24;
            let size = bytes::read_u32_le(chunk, offset as usize + 20).unwrap() as usize;
            let original = &chunk[start..start + size];
            let mut data = vec![0u8; 4 * EVTX_CHUNK_SIZE];
            let (names, templates) = (HashMap::new(), HashMap::new());
            let mut out = Out {
                data: &mut data,
                pos: start,
                names: &names,
                templates: &templates,
                added: Added::default(),
            };
            assert!(out.stream(&template.body, &[]).is_ok());
            let (end, added) = (out.pos, out.added);
            let written = &data[start..end];
            if written.len() == original.len() {
                // Links to other entries of the string table are left to the chunk writer.
                let mut original = original.to_vec();
                for (_, at) in &added.names {
                    original[*at as usize - start..][..4].fill(0);
                }
                assert_eq!(written, &original[..], "template at {offset}");
                same += 1;
            }
        });
        assert!(read > 1000, "{read}");
        assert!(same > 100, "{same}");
    }
}
