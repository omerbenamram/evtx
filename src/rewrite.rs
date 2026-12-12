//! BinXML taken out of the chunk it was written in, and written into another.
//!
//! A record's BinXML refers to its chunk by offset: to the names in the chunk's string table,
//! and to the template definition that its template instance fills in. [`Tok`] is that BinXML
//! with every name read and every template found: nothing in it refers to a chunk. The parse
//! functions read it from a chunk, from the bytes of a chunk that is gone (see
//! [`Space::Loose`]) or from a WEVT template, and [`ChunkWriter`] writes it into a chunk of its
//! own, as Windows writes a chunk: each template defined in the first record that uses it, each
//! name in the first place that uses it. The carve and the rebuild both write chunks with it.

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::Arc;

use bumpalo::Bump;

use crate::binxml::ir::MAX_BINXML_NESTING;
use crate::binxml::name::{is_xml_name, name_hash};
use crate::binxml::tokens::read_template_header;
use crate::binxml::tokens::token::*;
use crate::binxml::value_variant::value_ty::{
    BIN_XML, HEX_INT32, HEX_INT64, SIZE_T, STR_ARRAY, UTF16_STRING,
};
use crate::binxml::value_variant::{BinXmlValue, BinXmlValueType};
use crate::checksum_ieee;
use crate::err::DeserializationError;
use crate::evtx_chunk::EVTX_CHUNK_HEADER_SIZE;
use crate::evtx_parser::{EVTX_CHUNK_SIZE, EVTX_FILE_HEADER_SIZE};
use crate::evtx_record::EVTX_RECORD_MAGIC;
use crate::utils::{ByteCursor, bytes, utf16le_units};

/// Why BinXML could not be read. Only logged: the caller tries the next source.
pub(crate) type Fail = &'static str;

/// A name as UTF-16 code units, shared by every token that names it (see [`Names`]).
pub(crate) type Name = Arc<[u16]>;

/// How names are read, and each name read so far, kept once: a chunk can refer to one long
/// name from many places, and each token that does holds only a pointer to it.
#[derive(Debug, Default)]
pub(crate) struct Names {
    /// Whether a name is checked against its hash and for the NUL after it.
    strict: bool,
    seen: HashSet<Name>,
    /// The code units of the names kept.
    units: usize,
    /// The code units of the name being read.
    scratch: Vec<u16>,
}

impl Names {
    /// Names read where nothing says that a chunk holds them: each must be an XML name with
    /// the hash that its entry gives and a NUL after it.
    pub(crate) fn checked() -> Self {
        Names {
            strict: true,
            ..Names::default()
        }
    }

    /// Names of a chunk that the parser read, read as it reads them: each must be an XML
    /// name, and nothing else is checked.
    pub(crate) fn as_parser_reads() -> Self {
        Names::default()
    }

    /// How many code units the names kept hold.
    #[cfg(test)]
    pub(crate) fn units(&self) -> usize {
        self.units
    }

    /// About what the names kept take in memory, in bytes: their code units, and for each
    /// its counts and its place in the set.
    pub(crate) fn bytes(&self) -> usize {
        const EACH: usize = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<Name>() + 8;
        self.units * 2 + self.seen.len() * EACH
    }

    /// The name of the code units in `scratch`, if it is an XML name.
    fn intern(&mut self) -> Result<Name, Fail> {
        if let Some(name) = self.seen.get(&self.scratch[..]) {
            return Ok(name.clone());
        }
        let valid = String::from_utf16(&self.scratch).is_ok_and(|name| is_xml_name(&name));
        if !valid {
            return Err("not an XML name");
        }
        let name: Name = self.scratch.as_slice().into();
        self.units += name.len();
        self.seen.insert(name.clone());
        Ok(name)
    }
}

/// One BinXML token, with its names read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Tok {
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
pub(crate) struct Instance {
    /// The byte after the token, which nothing reads.
    pub(crate) unknown: u8,
    pub(crate) template_id: u32,
    /// The template's index in the caller's list.
    pub(crate) template: usize,
    pub(crate) values: Vec<Value>,
}

/// A substitution value of a template instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Value {
    pub(crate) value_type: u8,
    /// The descriptor's last byte.
    pub(crate) padding: u8,
    pub(crate) data: ValueData,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum ValueData {
    Bytes(Vec<u8>),
    /// A BinXML value, which can hold names and template instances of its own.
    BinXml(Vec<Tok>),
}

/// About what `toks` take in memory, in bytes, but for their names (see [`Names::bytes`]).
pub(crate) fn heap_size(toks: &[Tok]) -> usize {
    toks.iter()
        .map(|tok| {
            std::mem::size_of::<Tok>()
                + match tok {
                    Tok::Raw(bytes) => bytes.capacity(),
                    Tok::Instance(instance) => {
                        std::mem::size_of::<Instance>()
                            + instance
                                .values
                                .iter()
                                .map(|value| {
                                    std::mem::size_of::<Value>()
                                        + match &value.data {
                                            ValueData::Bytes(bytes) => bytes.capacity(),
                                            ValueData::BinXml(toks) => heap_size(toks),
                                        }
                                })
                                .sum::<usize>()
                    }
                    _ => 0,
                }
        })
        .sum()
}

/// A template definition with its names read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Template {
    pub(crate) guid: [u8; 16],
    pub(crate) body: Vec<Tok>,
}

impl Template {
    /// Whether a template instance whose values have these types can fill it in: each
    /// substitution has a value, of its type or empty (`NullType`). A `SizeT` substitution
    /// takes the pointer-sized `HexInt32` or `HexInt64` values that Windows writes for it: the
    /// sample logs hold 26,316 such values, and no other pair of types that differ.
    pub(crate) fn fits(&self, value_types: &[u8]) -> bool {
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

/// Templates, each kept once by its contents: adding a copy of a template gives the index of
/// the first. An index stays the same as more templates are added.
#[derive(Debug, Default)]
pub(crate) struct TemplateSet {
    templates: Vec<Template>,
    /// The templates, by a hash of their contents.
    by_hash: HashMap<u64, Vec<TemplateIndex>>,
    /// About what the templates take in memory, in bytes.
    template_bytes: usize,
}

impl TemplateSet {
    /// Adds `template`, unless a copy of it is there. Returns its index.
    pub(crate) fn add(&mut self, template: Template) -> TemplateIndex {
        // Use the map's random key. Template indices depend only on insertion order.
        let hash = self.by_hash.hasher().hash_one(&template);
        let same = self.by_hash.entry(hash).or_default();
        if let Some(&index) = same
            .iter()
            .find(|&&index| self.templates[index] == template)
        {
            return index;
        }
        same.push(self.templates.len());
        self.template_bytes += std::mem::size_of::<Template>()
            + heap_size(&template.body)
            + std::mem::size_of::<TemplateIndex>();
        self.templates.push(template);
        self.templates.len() - 1
    }

    /// The templates, by index.
    pub(crate) fn as_slice(&self) -> &[Template] {
        &self.templates
    }

    /// The templates, by index.
    pub(crate) fn into_vec(self) -> Vec<Template> {
        self.templates
    }

    /// About what it takes in memory, in bytes: its templates, and the hashes that find them.
    pub(crate) fn bytes(&self) -> usize {
        const HASH: usize = std::mem::size_of::<(u64, Vec<TemplateIndex>)>() + 8;
        self.template_bytes + self.by_hash.len() * HASH
    }
}

impl std::ops::Index<TemplateIndex> for TemplateSet {
    type Output = Template;

    fn index(&self, index: TemplateIndex) -> &Template {
        &self.templates[index]
    }
}

/// Where BinXML is read from, which says how its names and template definitions are found.
#[derive(Clone, Copy)]
pub(crate) enum Space<'a> {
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
    Wevt(&'a [u8]),
}

impl<'a> Space<'a> {
    fn bytes(self) -> &'a [u8] {
        match self {
            Space::Chunk(bytes) | Space::Loose(bytes) | Space::Wevt(bytes) => bytes,
        }
    }

    /// Keep offsets relative to the chunk, but bound all reads to the stream.
    fn cursor(self, start: usize, end: usize) -> Result<ByteCursor<'a>, Fail> {
        let bytes = self.bytes().get(..end).ok_or("BinXML out of bounds")?;
        ByteCursor::with_pos(bytes, start).map_err(|_| "BinXML out of bounds")
    }
}

/// A template, by its index in the list of templates that a chunk is written with.
pub(crate) type TemplateIndex = usize;

/// Finds the templates that template instances name.
pub(crate) trait Templates {
    /// The template for the instance that `request` describes, or why there is none: then the
    /// stream that holds the instance can't be read.
    fn find(&mut self, request: &Request<'_>) -> Result<TemplateIndex, Fail>;

    /// The names read so far, which say how names are read.
    fn names(&mut self) -> &mut Names;
}

/// What is known of the template of one template instance.
pub(crate) struct Request<'a> {
    pub(crate) space: Space<'a>,
    pub(crate) template_id: u32,
    pub(crate) def_offset: u32,
    /// The instance's own definition: its GUID and its body, when it has one.
    pub(crate) inline: Option<([u8; 16], std::ops::Range<usize>)>,
    pub(crate) value_types: &'a [u8],
}

fn truncated(_: DeserializationError) -> Fail {
    "BinXML ends early"
}

/// Read a template definition's header and step over its body.
fn template_definition(
    reader: &mut ByteCursor<'_>,
) -> Result<([u8; 16], std::ops::Range<usize>), Fail> {
    let header = read_template_header(reader).map_err(truncated)?;
    let start = reader.pos();
    reader
        .take_bytes(header.data_size as usize, "template body")
        .map_err(truncated)?;
    Ok((header.guid, start..reader.pos()))
}

/// A WEVT name starts at its hash. A chunk or loose name has a reference and a
/// string-table link before the hash. Only a non-inline reference can leave the stream.
fn read_name(
    space: Space<'_>,
    reader: &mut ByteCursor<'_>,
    names: &mut Names,
) -> Result<Name, Fail> {
    let (mut entry, inline) = match space {
        Space::Wevt(_) => (*reader, true),
        Space::Chunk(bytes) | Space::Loose(bytes) => {
            let offset = reader.u32().map_err(truncated)? as usize;
            // A loose record has lost the chunk that its offsets refer to.
            let at = if matches!(space, Space::Loose(_)) {
                reader.pos()
            } else {
                offset
            };
            let mut entry = ByteCursor::with_pos(bytes, at).map_err(truncated)?;
            let _next = entry.u32().map_err(truncated)?;
            (entry, at == reader.pos())
        }
    };
    let hash = entry.u16().map_err(truncated)?;
    let count = entry.u16().map_err(truncated)?;
    let units = entry
        .take_bytes(usize::from(count) * 2, "name")
        .map_err(truncated)?;
    names.scratch.clear();
    names.scratch.extend(utf16le_units(units));
    let nul = entry.u16().map_err(truncated)?;
    if names.strict || matches!(space, Space::Wevt(_)) {
        if nul != 0 {
            return Err("name without its NUL");
        }
        if name_hash(names.scratch.iter().copied()) != hash {
            return Err("name hash mismatch");
        }
    }
    let name = names.intern()?;
    if inline {
        reader
            .set_pos(entry.pos(), "name")
            .map_err(|_| "name past the end of its stream")?;
    }
    Ok(name)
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
pub(crate) fn read_stream(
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
    let bump = Bump::new();
    let mut reader = space.cursor(start, end)?;
    let mut toks = Vec::new();
    while reader.pos() < end {
        let token_at = reader.pos();
        let token = reader.u8().map_err(truncated)?;
        // The tokens that may carry `MORE` (the element start does as
        // `OPEN_START_ELEMENT_WITH_ATTRIBUTES`) are matched without it.
        let more = token & MORE != 0;
        let tok =
            match token & !MORE {
                EOF if !more => {
                    toks.push(Tok::Raw(vec![EOF]));
                    break;
                }
                OPEN_START_ELEMENT => {
                    let dependency = if definition {
                        Some(reader.array("dependency").map_err(truncated)?)
                    } else {
                        None
                    };
                    let _data_size = reader.u32().map_err(truncated)?;
                    let name = read_name(space, &mut reader, templates.names())?;
                    if token == OPEN_START_ELEMENT_WITH_ATTRIBUTES {
                        let _attribute_list_size = reader.u32().map_err(truncated)?;
                    }
                    Tok::Open {
                        token,
                        dependency,
                        name,
                    }
                }
                CLOSE_START_ELEMENT if !more => Tok::CloseStart,
                CLOSE_EMPTY_ELEMENT if !more => Tok::CloseEmpty,
                CLOSE_ELEMENT if !more => Tok::CloseElement,
                VALUE => {
                    let value_type = *reader.buf().get(reader.pos()).ok_or("BinXML ends early")?;
                    // A BinXML value in a value token would need its own reading; Windows writes
                    // none.
                    if value_type == BIN_XML || value_type & 0x80 != 0 && value_type != STR_ARRAY {
                        return Err("unsupported value token");
                    }
                    BinXmlValue::from_binxml_cursor_in(
                        &mut reader,
                        None,
                        encoding_rs::WINDOWS_1252,
                        &bump,
                    )
                    .map_err(|_| "unreadable value")?;
                    Tok::Raw(bytes[token_at..reader.pos()].to_vec())
                }
                ATTRIBUTE | ENTITY_REF | PI_TARGET if !more || token & !MORE != PI_TARGET => {
                    Tok::Named {
                        token,
                        name: read_name(space, &mut reader, templates.names())?,
                    }
                }
                // Tokens without names, written as they are.
                CDATA | CHAR_REF | PI_DATA | FRAGMENT_HEADER
                    if !more || matches!(token & !MORE, CDATA | CHAR_REF) =>
                {
                    let len = match token & !MORE {
                        FRAGMENT_HEADER => 3,
                        CHAR_REF => 2,
                        // A count of UTF-16 code units, then the text.
                        _ => usize::from(reader.u16().map_err(truncated)?) * 2,
                    };
                    reader.take_bytes(len, "token").map_err(truncated)?;
                    Tok::Raw(bytes[token_at..reader.pos()].to_vec())
                }
                NORMAL_SUBSTITUTION | OPTIONAL_SUBSTITUTION if !more => {
                    let index = reader.u16().map_err(truncated)?;
                    let value_type = reader.u8().map_err(truncated)?;
                    if BinXmlValueType::from_u8(value_type).is_none() {
                        return Err("unknown substitution type");
                    }
                    Tok::Substitution {
                        token,
                        index,
                        value_type,
                    }
                }
                TEMPLATE_INSTANCE if !more && !definition => Tok::Instance(Box::new(
                    read_instance(space, &mut reader, templates, depth)?,
                )),
                _ => return Err("unknown token"),
            };
        toks.push(tok);
    }
    Ok(toks)
}

/// The parts of a template instance (after its token) that say how long it is.
pub(crate) struct InstanceLayout {
    pub(crate) unknown: u8,
    pub(crate) template_id: u32,
    pub(crate) def_offset: u32,
    /// Where the definition offset field ends.
    pub(crate) at: usize,
    /// The instance's own definition, which starts at `at`: its GUID and its body.
    pub(crate) inline: Option<([u8; 16], std::ops::Range<usize>)>,
    /// Each value's descriptor: size, type and last byte.
    pub(crate) descriptors: Vec<(u16, u8, u8)>,
    /// Where the values start.
    pub(crate) values_at: usize,
    /// Where they end.
    pub(crate) end: usize,
}

/// Reads the layout of the template instance whose token is just before `pos`, ending by
/// `end`.
pub(crate) fn instance_layout(
    space: Space<'_>,
    pos: usize,
    end: usize,
) -> Result<InstanceLayout, Fail> {
    read_layout(space, &mut space.cursor(pos, end)?)
}

fn read_layout(space: Space<'_>, reader: &mut ByteCursor<'_>) -> Result<InstanceLayout, Fail> {
    let unknown = reader.u8().map_err(truncated)?;
    let template_id = reader.u32().map_err(truncated)?;
    let def_offset = reader.u32().map_err(truncated)?;
    let at = reader.pos();
    let inline = has_inline_definition(space, at, template_id, def_offset)
        .then(|| template_definition(reader))
        .transpose()?;
    let count = reader.u32().map_err(truncated)? as usize;
    let table = reader
        .take_bytes(count.saturating_mul(4), "descriptors")
        .map_err(|_| "more values than bytes")?;
    let values_at = reader.pos();
    let mut descriptors = Vec::with_capacity(count);
    for &[lo, hi, value_type, padding] in table.as_chunks::<4>().0 {
        let size = u16::from_le_bytes([lo, hi]);
        reader
            .take_bytes(usize::from(size), "value")
            .map_err(truncated)?;
        descriptors.push((size, value_type, padding));
    }
    Ok(InstanceLayout {
        unknown,
        template_id,
        def_offset,
        at,
        inline,
        descriptors,
        values_at,
        end: reader.pos(),
    })
}

fn read_instance(
    space: Space<'_>,
    reader: &mut ByteCursor<'_>,
    templates: &mut dyn Templates,
    depth: usize,
) -> Result<Instance, Fail> {
    let layout = read_layout(space, reader)?;
    let bytes = space.bytes();
    let value_types: Vec<u8> = layout.descriptors.iter().map(|d| d.1).collect();
    let template = templates.find(&Request {
        space,
        template_id: layout.template_id,
        def_offset: layout.def_offset,
        inline: layout.inline,
        value_types: &value_types,
    })?;
    let mut values = Vec::with_capacity(layout.descriptors.len());
    let mut at = layout.values_at;
    for &(size, value_type, padding) in &layout.descriptors {
        let range = at..at + usize::from(size);
        at = range.end;
        let data = if value_type == BIN_XML && size > 0 {
            // One whose tokens can't be read can't be written either: its bytes name things by
            // their offsets in the chunk that they were read from, so that they would render
            // otherwise in another chunk. The stream it is in can't be read.
            ValueData::BinXml(read_stream(
                space,
                range.start,
                range.end,
                false,
                templates,
                depth + 1,
            )?)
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
pub(crate) fn read_chunk_template(
    chunk: &[u8],
    def_offset: u32,
    names: &mut Names,
) -> Result<Template, Fail> {
    let at = def_offset as usize;
    if at < EVTX_CHUNK_HEADER_SIZE {
        return Err("definition inside the chunk header");
    }
    let mut reader =
        ByteCursor::with_pos(chunk, at).map_err(|_| "template definition out of bounds")?;
    let (guid, body) = template_definition(&mut reader)?;
    let body = read_definition_body(Space::Chunk(chunk), body.start, body.end, names)?;
    Ok(Template { guid, body })
}

/// Reads the template with `guid` whose BinXML (with its names inline, from a provider's
/// manifest) is `fragment`. Its BinXML must end as a template does: with its root element
/// closed and the end-of-stream token. A template cut short, or with zeros over its end, would
/// otherwise read as one with fewer elements, and leave values out without a word.
pub(super) fn read_wevt_template(
    guid: [u8; 16],
    fragment: &[u8],
    names: &mut Names,
) -> Result<Template, Fail> {
    let body = read_definition_body(Space::Wevt(fragment), 0, fragment.len(), names)?;
    if !matches!(body.last(), Some(Tok::Raw(raw)) if raw == &[EOF]) {
        return Err("a template without its end");
    }
    let mut depth = 0usize;
    for tok in &body {
        match tok {
            Tok::Open { .. } => depth += 1,
            Tok::CloseEmpty | Tok::CloseElement => {
                depth = depth
                    .checked_sub(1)
                    .ok_or("a template that closes more than it opens")?
            }
            _ => {}
        }
    }
    if depth != 0 {
        return Err("a template whose elements are not all closed");
    }
    Ok(Template { guid, body })
}

/// Reads a template definition's body, which holds no instances.
pub(crate) fn read_definition_body(
    space: Space<'_>,
    start: usize,
    end: usize,
    names: &mut Names,
) -> Result<Vec<Tok>, Fail> {
    struct NoInstances<'n>(&'n mut Names);
    impl Templates for NoInstances<'_> {
        fn find(&mut self, _: &Request<'_>) -> Result<TemplateIndex, Fail> {
            Err("a template instance in a template definition")
        }
        fn names(&mut self) -> &mut Names {
            self.0
        }
    }
    let body = read_stream(space, start, end, true, &mut NoInstances(names), 0)?;
    if !body.iter().any(|tok| matches!(tok, Tok::Open { .. })) {
        return Err("a template without an element");
    }
    Ok(body)
}

/// The name of a value type, for the template made up for a record whose template is lost.
fn value_type_name(value_type: u8) -> String {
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
const MADE_UP_ROOT: &str = "Event";
const MADE_UP_ELEMENT: &str = "UnknownTemplate";
const MADE_UP_ID_ATTRIBUTE: &str = "TemplateId";
const MADE_UP_TYPE_ATTRIBUTE: &str = "Type";
const MADE_UP_VALUE_PREFIX: &str = "Value";

/// A template for a record whose template is found nowhere, so that its values still come
/// out: `<Event><UnknownTemplate TemplateId="0x…"><Value0 Type="UInt16">…</Value0>…`, one
/// element for each value, in order, with its type. Its GUID starts with the template ID, as
/// the lost template's does, and is zeros after that.
pub(crate) fn made_up_template(template_id: u32, value_types: &[u8]) -> Template {
    fn name(text: &str) -> Name {
        text.encode_utf16().collect()
    }
    fn text(value: &str) -> Tok {
        let units: Vec<u16> = value.encode_utf16().collect();
        let mut raw = vec![VALUE, UTF16_STRING];
        raw.extend_from_slice(&(units.len() as u16).to_le_bytes());
        raw.extend(units.iter().flat_map(|unit| unit.to_le_bytes()));
        Tok::Raw(raw)
    }
    fn open(name_text: &str, attributes: bool) -> Tok {
        Tok::Open {
            token: if attributes {
                OPEN_START_ELEMENT_WITH_ATTRIBUTES
            } else {
                OPEN_START_ELEMENT
            },
            dependency: Some([0xff, 0xff]),
            name: name(name_text),
        }
    }
    let mut body = vec![
        Tok::Raw(vec![FRAGMENT_HEADER, 0x01, 0x01, 0x00]),
        open(MADE_UP_ROOT, false),
        Tok::CloseStart,
        open(MADE_UP_ELEMENT, true),
        Tok::Named {
            token: ATTRIBUTE,
            name: name(MADE_UP_ID_ATTRIBUTE),
        },
        text(&format!("{template_id:#010x}")),
        Tok::CloseStart,
    ];
    for (index, &value_type) in value_types.iter().enumerate() {
        body.extend([
            open(&format!("{MADE_UP_VALUE_PREFIX}{index}"), true),
            Tok::Named {
                token: ATTRIBUTE,
                name: name(MADE_UP_TYPE_ATTRIBUTE),
            },
            text(&value_type_name(value_type)),
            Tok::CloseStart,
            Tok::Substitution {
                token: NORMAL_SUBSTITUTION,
                index: index as u16,
                value_type,
            },
            Tok::CloseElement,
        ]);
    }
    body.extend([Tok::CloseElement, Tok::CloseElement, Tok::Raw(vec![EOF])]);
    let mut guid = [0u8; 16];
    guid[..4].copy_from_slice(&template_id.to_le_bytes());
    Template { guid, body }
}

/// A record to write: its header fields and its BinXML.
pub(crate) struct RecordToWrite<'t> {
    pub(crate) event_record_id: u64,
    pub(crate) filetime: u64,
    pub(crate) body: &'t [Tok],
}

/// Where the records of a chunk that [`ChunkWriter`] writes end at the latest: Windows ends
/// them 8 bytes before the end of the chunk at the latest (the sample logs' chunks end them
/// there, and in no byte after).
const MAX_FREE_SPACE_OFFSET: usize = EVTX_CHUNK_SIZE - 8;

/// Writes records into chunks of their own.
pub(crate) struct ChunkWriter {
    data: Vec<u8>,
    /// Where the next record goes.
    pos: usize,
    /// Where the last record starts.
    last_record: usize,
    records: u64,
    /// The names written, and where.
    names: HashMap<Name, u32>,
    /// The first name entry of each of the string table's 64 buckets.
    buckets: [u32; 64],
    /// The first template definition of each of the template table's 32 buckets.
    template_buckets: [u32; 32],
    /// The templates defined, by index, and where.
    templates: HashMap<usize, u32>,
    /// The IDs of the first and the last record written with [`add`](Self::add).
    first_id: Option<u64>,
    last_id: u64,
}

/// What [`ChunkWriter::pack`] did with a record.
pub(crate) enum Packed {
    /// It is in the chunk, where the footprint says.
    In(Footprint),
    /// The chunk had no room for it: here is the chunk. The writer is a new, empty one, and
    /// the record is not in it yet.
    Full(ChunkWriter),
    /// It does not fit even in an empty chunk.
    TooLarge,
}

/// What a record added to a chunk, to take back if it doesn't fit.
#[derive(Default)]
struct Added {
    names: Vec<(Name, u32)>,
    templates: Vec<(usize, u32)>,
}

/// Where a record was written in its chunk, and what later records may use of it: its size,
/// and the names and template definitions it holds, with their offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Footprint {
    pub(crate) size: u32,
    names: Box<[(Name, u32)]>,
    templates: Box<[(usize, u32)]>,
}

impl ChunkWriter {
    pub(crate) fn new() -> Self {
        ChunkWriter {
            data: vec![0; EVTX_CHUNK_SIZE],
            pos: EVTX_CHUNK_HEADER_SIZE,
            last_record: EVTX_CHUNK_HEADER_SIZE,
            records: 0,
            names: HashMap::new(),
            buckets: [0; 64],
            template_buckets: [0; 32],
            templates: HashMap::new(),
            first_id: None,
            last_id: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.records == 0
    }

    /// Writes `record`, if it fits, and says where it went.
    pub(crate) fn add<T: Borrow<Template>>(
        &mut self,
        record: &RecordToWrite<'_>,
        templates: &[T],
    ) -> Option<Footprint> {
        self.add_where(record, templates, |_| true)
    }

    /// Writes `record` into this chunk if it fits; else, if the chunk holds records, gives
    /// the chunk back and starts a new one, into which the caller writes the record next (its
    /// templates may have to be found again for it).
    pub(crate) fn pack<T: Borrow<Template>>(
        &mut self,
        record: &RecordToWrite<'_>,
        templates: &[T],
    ) -> Packed {
        if let Some(footprint) = self.add(record, templates) {
            return Packed::In(footprint);
        }
        if self.is_empty() {
            return Packed::TooLarge;
        }
        Packed::Full(std::mem::replace(self, ChunkWriter::new()))
    }

    /// Writes `record` if it fits as `footprint` says, as it did when the chunk was planned.
    pub(crate) fn add_as<T: Borrow<Template>>(
        &mut self,
        record: &RecordToWrite<'_>,
        templates: &[T],
        footprint: &Footprint,
    ) -> bool {
        self.add_where(record, templates, |written| written == footprint)
            .is_some()
    }

    /// Writes `record` if it fits and `keep` takes where it went.
    fn add_where<T: Borrow<Template>>(
        &mut self,
        record: &RecordToWrite<'_>,
        templates: &[T],
        keep: impl FnOnce(&Footprint) -> bool,
    ) -> Option<Footprint> {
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
        let footprint = written.ok().map(|()| Footprint {
            size: (end - start) as u32,
            names: added.names.into(),
            templates: added.templates.into(),
        });
        // Windows leaves the last 8 bytes of a chunk free, and other readers (libevtx) miss a
        // record that ends in them.
        let fits = end <= MAX_FREE_SPACE_OFFSET;
        let Some(footprint) = footprint.filter(|footprint| fits && keep(footprint)) else {
            // What it wrote is past the free space: the parser doesn't read it.
            self.data[start..].fill(0);
            return None;
        };
        self.keep(start, &footprint, templates);
        self.first_id.get_or_insert(record.event_record_id);
        self.last_id = record.event_record_id;
        Some(footprint)
    }

    /// Writes a stand-in for a record that was planned with `footprint` and can't be written
    /// now: its bytes are zeros, so that it is no record, but for the names and template
    /// definitions that later records use, which are where they were planned.
    pub(crate) fn stand_in<T: Borrow<Template>>(&mut self, footprint: &Footprint, templates: &[T]) {
        let start = self.pos;
        let end = start + footprint.size as usize;
        self.data[start..end].fill(0);
        for (name, offset) in &footprint.names {
            // Its entry, as `Out::name` writes it: link, hash, count, characters, NUL.
            let mut out = self.out_at(*offset as usize + 4, &[]);
            let written = out
                .put(&name_hash(name.iter().copied()).to_le_bytes())
                .and_then(|()| out.put(&(name.len() as u16).to_le_bytes()))
                .and_then(|()| {
                    name.iter()
                        .try_for_each(|unit| out.put(&unit.to_le_bytes()))
                });
            debug_assert!(written.is_ok(), "a name planned in the chunk");
        }
        for &(index, offset) in &footprint.templates {
            // The names that the record wrote before the definition are its references'.
            let before: Vec<(Name, u32)> = footprint
                .names
                .iter()
                .filter(|(_, at)| *at < offset)
                .cloned()
                .collect();
            let mut out = self.out_at(offset as usize, &before);
            let written = out.definition(templates[index].borrow(), templates);
            debug_assert!(written.is_ok(), "a definition planned in the chunk");
        }
        self.keep(start, footprint, templates);
    }

    /// A record being written at `pos`, after `names` of its own.
    fn out_at(&mut self, pos: usize, names: &[(Name, u32)]) -> Out<'_> {
        Out {
            data: &mut self.data,
            pos,
            names: &self.names,
            templates: &self.templates,
            added: Added {
                names: names.to_vec(),
                templates: Vec::new(),
            },
        }
    }

    /// Takes the record written at `start` as `footprint` says.
    fn keep<T: Borrow<Template>>(&mut self, start: usize, footprint: &Footprint, templates: &[T]) {
        for (name, offset) in footprint.names.iter().cloned() {
            // Link the entry into its bucket of the string table.
            let bucket = usize::from(name_hash(name.iter().copied())) % 64;
            let entry = offset as usize;
            self.data[entry..entry + 4].copy_from_slice(&self.buckets[bucket].to_le_bytes());
            self.buckets[bucket] = offset;
            self.names.insert(name, offset);
        }
        for &(index, offset) in footprint.templates.iter() {
            // Link the definition into its bucket of the template table, as Windows does: by
            // the hash of its GUID's 8 UTF-16 code units, which a name's hash is too.
            let guid = templates[index].borrow().guid;
            let bucket = usize::from(name_hash(utf16le_units(&guid))) % 32;
            let entry = offset as usize;
            self.data[entry..entry + 4]
                .copy_from_slice(&self.template_buckets[bucket].to_le_bytes());
            self.template_buckets[bucket] = offset;
        }
        self.templates.extend(footprint.templates.iter().copied());
        self.last_record = start;
        self.pos = start + footprint.size as usize;
        self.records += 1;
    }

    /// The chunk, with a header for the records written. Its header names a reversed ID range
    /// (first 1, last 0), which says nothing about its records' IDs
    /// (`EvtxChunkHeader::record_id_range`): so the parser neither starts a log at it nor stops
    /// at a record before its free space.
    pub(crate) fn finish(self) -> Vec<u8> {
        let records = self.records;
        self.finish_with(1, records, 1, 0)
    }

    /// The chunk of a log, with a header as Windows writes it: its records are numbered from
    /// `first_number` on, in the order written, and its ID range is that of the first and the
    /// last record written, which must be in the order of their IDs.
    pub(crate) fn finish_numbered(self, first_number: u64) -> Vec<u8> {
        let last_number = first_number + self.records.saturating_sub(1);
        let (first_id, last_id) = (self.first_id.unwrap_or(1), self.last_id);
        self.finish_with(first_number, last_number, first_id, last_id)
    }

    /// Where the next record goes, from the start of the chunk.
    pub(crate) fn position(&self) -> usize {
        self.pos
    }

    /// The number of records written.
    pub(crate) fn records(&self) -> u64 {
        self.records
    }

    fn finish_with(
        mut self,
        first_number: u64,
        last_number: u64,
        first_id: u64,
        last_id: u64,
    ) -> Vec<u8> {
        let data = &mut self.data;
        data[..8].copy_from_slice(b"ElfChnk\0");
        data[8..16].copy_from_slice(&first_number.to_le_bytes());
        data[16..24].copy_from_slice(&last_number.to_le_bytes());
        data[24..32].copy_from_slice(&first_id.to_le_bytes());
        data[32..40].copy_from_slice(&last_id.to_le_bytes());
        data[40..44].copy_from_slice(&128u32.to_le_bytes());
        data[44..48].copy_from_slice(&(self.last_record as u32).to_le_bytes());
        data[48..52].copy_from_slice(&(self.pos as u32).to_le_bytes());
        let events = checksum_ieee(&data[EVTX_CHUNK_HEADER_SIZE..self.pos]);
        data[52..56].copy_from_slice(&events.to_le_bytes());
        for (i, offset) in self.buckets.iter().enumerate() {
            data[128 + i * 4..132 + i * 4].copy_from_slice(&offset.to_le_bytes());
        }
        for (i, offset) in self.template_buckets.iter().enumerate() {
            data[384 + i * 4..388 + i * 4].copy_from_slice(&offset.to_le_bytes());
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

    fn record<T: Borrow<Template>>(
        &mut self,
        record: &RecordToWrite<'_>,
        templates: &[T],
    ) -> Result<(), Full> {
        let start = self.pos;
        self.put(EVTX_RECORD_MAGIC)?;
        self.put(&[0; 4])?;
        self.put(&record.event_record_id.to_le_bytes())?;
        self.put(&record.filetime.to_le_bytes())?;
        self.stream(record.body, templates)?;
        // Windows pads each record to a multiple of 8 bytes with zeros after its BinXML.
        let padding = (8 - (self.pos + 4 - start) % 8) % 8;
        self.put(&[0; 8][..padding])?;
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
        self.put(&name_hash(name.iter().copied()).to_le_bytes())?;
        self.put(&(name.len() as u16).to_le_bytes())?;
        for unit in name.iter() {
            self.put(&unit.to_le_bytes())?;
        }
        self.put(&[0, 0])?;
        self.added.names.push((name.clone(), offset));
        Ok(())
    }

    /// Writes tokens, with the sizes of their elements and attribute lists.
    fn stream<T: Borrow<Template>>(&mut self, toks: &[Tok], templates: &[T]) -> Result<(), Full> {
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
                    let attributes_at = if *token & MORE != 0 {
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
                    self.put(&[CLOSE_START_ELEMENT])?;
                }
                Tok::CloseEmpty => {
                    self.end_attributes(&mut open);
                    self.put(&[CLOSE_EMPTY_ELEMENT])?;
                    self.end_element(&mut open);
                }
                Tok::CloseElement => {
                    self.put(&[CLOSE_ELEMENT])?;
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

    /// Writes the definition of `template`: next offset, GUID, size, body.
    fn definition<T: Borrow<Template>>(
        &mut self,
        template: &Template,
        templates: &[T],
    ) -> Result<(), Full> {
        self.put(&[0; 4])?;
        self.put(&template.guid)?;
        let size_at = self.pos;
        self.put(&[0; 4])?;
        self.stream(&template.body, templates)?;
        let size = (self.pos - size_at - 4) as u32;
        self.patch_u32(size_at, size);
        Ok(())
    }

    fn instance<T: Borrow<Template>>(
        &mut self,
        instance: &Instance,
        templates: &[T],
    ) -> Result<(), Full> {
        self.put(&[TEMPLATE_INSTANCE, instance.unknown])?;
        self.put(&instance.template_id.to_le_bytes())?;
        let known = self.templates.get(&instance.template).copied().or_else(|| {
            let added = self.added.templates.iter();
            let added = added.clone().find(|(index, _)| *index == instance.template);
            added.map(|(_, offset)| *offset)
        });
        match known {
            Some(offset) => self.put(&offset.to_le_bytes())?,
            None => {
                // The definition follows the instance, as in the first record that uses it.
                let offset = (self.pos + 4) as u32;
                self.put(&offset.to_le_bytes())?;
                self.definition(templates[instance.template].borrow(), templates)?;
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

/// A file header for `chunk_count` chunks: the oldest chunk is the first. A log of carved chunks
/// is marked `dirty`, since it wasn't closed.
pub(crate) fn file_header(chunk_count: usize, next_record_id: u64, dirty: bool) -> Vec<u8> {
    let mut file_header = vec![0u8; EVTX_FILE_HEADER_SIZE];
    file_header[..8].copy_from_slice(b"ElfFile\0");
    let last_chunk = chunk_count.saturating_sub(1) as u64;
    file_header[16..24].copy_from_slice(&last_chunk.to_le_bytes());
    file_header[24..32].copy_from_slice(&next_record_id.to_le_bytes());
    file_header[32..36].copy_from_slice(&128u32.to_le_bytes());
    file_header[36..38].copy_from_slice(&1u16.to_le_bytes());
    file_header[38..40].copy_from_slice(&3u16.to_le_bytes());
    file_header[40..42].copy_from_slice(&(EVTX_FILE_HEADER_SIZE as u16).to_le_bytes());
    // The parser counts the chunks from the file size, past what fits here.
    let chunk_count = u16::try_from(chunk_count).unwrap_or(u16::MAX);
    file_header[42..44].copy_from_slice(&chunk_count.to_le_bytes());
    // DIRTY.
    file_header[120..124].copy_from_slice(&u32::from(dirty).to_le_bytes());
    let checksum = checksum_ieee(&file_header[..120]);
    file_header[124..128].copy_from_slice(&checksum.to_le_bytes());
    file_header
}

/// Calls `f` with each chunk of each sample log that starts with the chunk magic.
#[cfg(test)]
pub(crate) fn sample_chunks(mut f: impl FnMut(&[u8])) {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/samples");
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|ext| ext != "evtx") {
            continue;
        }
        let log = std::fs::read(&path).unwrap();
        let chunks = log.get(EVTX_FILE_HEADER_SIZE..).unwrap_or_default();
        for chunk in chunks.chunks_exact(EVTX_CHUNK_SIZE) {
            if chunk.starts_with(b"ElfChnk\0") {
                f(chunk);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The template definitions of the sample logs' chunks: chunk and offset.
    fn sample_templates(mut f: impl FnMut(&[u8], u32)) {
        crate::rewrite::sample_chunks(|chunk| {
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
        });
    }

    #[test]
    fn only_referenced_chunk_names_can_be_outside_the_stream() {
        let mut bytes = vec![OPEN_START_ELEMENT, 0xff, 0xff, 0, 0, 0, 0, 12, 0, 0, 0, EOF];
        bytes.extend([0, 0, 0, 0, b'X', 0, 1, 0, b'X', 0, 0, 0]);
        let mut names = Names::checked();
        read_definition_body(Space::Chunk(&bytes), 0, 12, &mut names).unwrap();
        // Move the name inline. Its bytes still fit in the chunk, but not this definition.
        bytes[7] = 11;
        bytes.remove(11);
        assert_eq!(
            read_definition_body(Space::Chunk(&bytes), 0, 12, &mut names).unwrap_err(),
            "name past the end of its stream"
        );
    }

    #[test]
    fn an_inline_instance_must_fit_its_stream_including_values() {
        let mut bytes = vec![0x73, 1, 2, 3, 4, 9, 0, 0, 0];
        let mut guid = [0; 16];
        guid[..4].copy_from_slice(&[1, 2, 3, 4]);
        bytes.extend([0; 4]);
        bytes.extend(guid);
        bytes.extend([1, 0, 0, 0, EOF]);
        bytes.extend([1, 0, 0, 0, 2, 0, UTF16_STRING, 0x7a, b'X', 0]);
        for space in [Space::Chunk(&bytes), Space::Loose(&bytes)] {
            for end in 0..bytes.len() {
                assert!(instance_layout(space, 0, end).is_err(), "end {end}");
            }
            let layout = instance_layout(space, 0, bytes.len()).unwrap();
            assert_eq!(layout.inline, Some((guid, 33..34)));
            assert_eq!(layout.unknown, 0x73);
            assert_eq!(layout.descriptors, [(2, UTF16_STRING, 0x7a)]);
            assert_eq!(layout.end, bytes.len());
        }
    }

    #[test]
    fn distinct_templates_in_one_hash_bucket_keep_their_indices() {
        let mut templates = TemplateSet::default();
        let first = made_up_template(7, &[UTF16_STRING]);
        let other = made_up_template(7, &[HEX_INT32]);
        assert_eq!(templates.add(first.clone()), 0);
        // Put the first template in the other one's bucket to force a collision.
        let hash = templates.by_hash.hasher().hash_one(&other);
        templates.by_hash.insert(hash, vec![0]);
        assert_eq!(templates.add(other.clone()), 1);
        assert_eq!(templates.by_hash[&hash], [0, 1]);
        assert_eq!(templates.add(first), 0);
        assert_eq!(templates.add(other), 1);
    }

    #[test]
    fn a_name_that_a_template_names_many_times_is_kept_once() {
        // A crafted chunk: one name of 10,000 characters, and a template of 2,000 elements
        // that all name it. Each element holds a pointer to the one name, not a copy: 20 KB,
        // not 40 MB.
        let mut chunk = vec![0u8; EVTX_CHUNK_SIZE];
        let name: Vec<u16> = "N".repeat(10_000).encode_utf16().collect();
        let name_at = 600;
        let mut entry = vec![0; 4];
        entry.extend(name_hash(name.iter().copied()).to_le_bytes());
        entry.extend((name.len() as u16).to_le_bytes());
        entry.extend(name.iter().flat_map(|unit| unit.to_le_bytes()));
        entry.extend([0, 0]);
        chunk[name_at..name_at + entry.len()].copy_from_slice(&entry);
        let mut body = vec![FRAGMENT_HEADER, 1, 1, 0];
        for _ in 0..2000 {
            body.extend([OPEN_START_ELEMENT, 0xff, 0xff, 0, 0, 0, 0]);
            body.extend((name_at as u32).to_le_bytes());
            body.push(CLOSE_EMPTY_ELEMENT);
        }
        body.push(EOF);
        let def_at = 30_000;
        let mut definition = vec![0; 4];
        definition.extend([0x42; 16]);
        definition.extend((body.len() as u32).to_le_bytes());
        definition.extend(body);
        chunk[def_at..def_at + definition.len()].copy_from_slice(&definition);

        let mut names = Names::checked();
        let template = read_chunk_template(&chunk, def_at as u32, &mut names).unwrap();
        assert_eq!(names.units(), 10_000);
        let opened: Vec<&Name> = template
            .body
            .iter()
            .filter_map(|tok| match tok {
                Tok::Open { name, .. } => Some(name),
                _ => None,
            })
            .collect();
        assert_eq!(opened.len(), 2000);
        assert!(opened.iter().all(|name| Arc::ptr_eq(name, opened[0])));
    }

    #[test]
    fn a_template_written_where_it_was_is_the_same_bytes() {
        // A definition whose names are all its own, written at its own offset, comes out as
        // Windows wrote it: element and attribute list sizes, name entries and all.
        let (mut same, mut read) = (0, 0);
        sample_templates(|chunk, offset| {
            let Ok(template) = read_chunk_template(chunk, offset, &mut Names::checked()) else {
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
            assert!(out.stream::<Template>(&template.body, &[]).is_ok());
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
