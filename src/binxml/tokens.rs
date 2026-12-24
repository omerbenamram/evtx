use crate::err::{DeserializationError, DeserializationResult as Result, Result as EvtxResult};

use crate::Guid;

use crate::AnsiCodec;
use crate::ChunkOffset;
use crate::binxml::name::read_name_ref;
use crate::binxml::value_variant::{BinXmlValue, BinXmlValueType};
use crate::evtx_chunk::EvtxChunk;
use crate::model::ir::List;
use crate::utils::{ByteCursor, Utf16LeSlice};

use log::{trace, warn};
use std::cmp::Ordering;

use bumpalo::Bump;

/// Where a BinXML stream lives and how to decode it.
///
/// Offsets inside the stream are relative to `data`: `chunk.data` for EVTX chunk streams, the
/// fragment blob for WEVT_TEMPLATE streams. `chunk` is `None` exactly for WEVT_TEMPLATE
/// streams, which also means names are stored inline rather than in the chunk string table.
#[derive(Clone, Copy)]
pub(crate) struct Stream<'a> {
    pub(crate) data: &'a [u8],
    pub(crate) chunk: Option<&'a EvtxChunk<'a>>,
    pub(crate) ansi_codec: AnsiCodec,
    pub(crate) bump: &'a Bump,
}

impl<'a> Stream<'a> {
    pub(crate) fn chunk(chunk: &'a EvtxChunk<'a>, bump: &'a Bump) -> Self {
        Stream {
            data: chunk.data,
            chunk: Some(chunk),
            ansi_codec: chunk.settings.get_ansi_codec(),
            bump,
        }
    }

    pub(crate) fn wevt(data: &'a [u8], ansi_codec: AnsiCodec, bump: &'a Bump) -> Self {
        Stream {
            data,
            chunk: None,
            ansi_codec,
            bump,
        }
    }
}

/// Receives the tokens [`walk_tokens`] parses. Every token defaults to being ignored.
pub(crate) trait TokenSink<'a> {
    /// A template instance, whose body starts at `cursor`. The sink reads it, with
    /// [`read_template_values_cursor`], into a list of its own kind.
    fn template_instance(
        &mut self,
        src: Stream<'a>,
        cursor: &mut ByteCursor<'a>,
    ) -> EvtxResult<()> {
        let mut ignored: Vec<BinXmlValue<'a>> = Vec::new();
        read_template_values_cursor(cursor, src.ansi_codec, src.bump, &mut ignored)?;
        Ok(())
    }
    /// An element start; `dependency` is its DependencyId in a template definition, `None` for
    /// none (0xFFFF) or outside one.
    fn open_start(&mut self, _name: ChunkOffset, _dependency: Option<u16>) -> EvtxResult<()> {
        Ok(())
    }
    fn close_start(&mut self) -> EvtxResult<()> {
        Ok(())
    }
    fn close_empty(&mut self) -> EvtxResult<()> {
        Ok(())
    }
    fn close_element(&mut self) -> EvtxResult<()> {
        Ok(())
    }
    fn value(&mut self, _value: BinXmlValue<'a>) -> EvtxResult<()> {
        Ok(())
    }
    fn attribute(&mut self, _name: ChunkOffset) -> EvtxResult<()> {
        Ok(())
    }
    fn entity_ref(&mut self, _name: ChunkOffset) -> EvtxResult<()> {
        Ok(())
    }
    fn pi_target(&mut self, _name: ChunkOffset) -> EvtxResult<()> {
        Ok(())
    }
    fn pi_data(&mut self, _data: Utf16LeSlice<'a>) -> EvtxResult<()> {
        Ok(())
    }
    fn cdata(&mut self, _text: Utf16LeSlice<'a>) -> EvtxResult<()> {
        Ok(())
    }
    fn char_ref(&mut self, _ch: u16) -> EvtxResult<()> {
        Ok(())
    }
    fn substitution(&mut self, _id: u16, _optional: bool) -> EvtxResult<()> {
        Ok(())
    }
}

/// Parse the BinXML token stream `src.data[start..start + len]` (up to EOF), handing each
/// token to `sink`. Template definitions (`has_dep_id`) carry dependency IDs on element starts.
pub(crate) fn walk_tokens<'a>(
    src: Stream<'a>,
    start: usize,
    len: usize,
    has_dep_id: bool,
    sink: &mut impl TokenSink<'a>,
) -> EvtxResult<()> {
    let mut cursor = ByteCursor::with_pos(src.data, start)?;
    // Public record offsets/sizes may be edited by callers; oversized windows still
    // report the cursor's normal truncation error, including on 32-bit targets.
    let end = start.saturating_add(len);
    let inline_names = src.chunk.is_none();

    while cursor.pos() < end {
        let token = cursor.u8()?;
        match token {
            token::EOF => break,
            token::TEMPLATE_INSTANCE => sink.template_instance(src, &mut cursor)?,
            token::OPEN_START_ELEMENT | token::OPEN_START_ELEMENT_WITH_ATTRIBUTES => {
                let (name, dependency) = read_open_start_element_cursor(
                    &mut cursor,
                    token & 0x40 != 0,
                    has_dep_id,
                    inline_names,
                )?;
                sink.open_start(name, dependency)?
            }
            0x02 => sink.close_start()?,
            0x03 => sink.close_empty()?,
            0x04 => sink.close_element()?,
            0x05 | 0x45 => sink.value(BinXmlValue::from_binxml_cursor_in(
                &mut cursor,
                None,
                src.ansi_codec,
                src.bump,
            )?)?,
            0x06 | 0x46 => sink.attribute(read_name_ref(&mut cursor, inline_names)?)?,
            0x09 | 0x49 => sink.entity_ref(read_name_ref(&mut cursor, inline_names)?)?,
            0x0a => sink.pi_target(read_name_ref(&mut cursor, inline_names)?)?,
            0x0b => sink.pi_data(read_processing_instruction_data_cursor(&mut cursor)?)?,
            0x0d | 0x0e => sink.substitution(
                read_substitution_descriptor_cursor(&mut cursor)?,
                token == 0x0e,
            )?,
            token::FRAGMENT_HEADER => {
                cursor.u8_named("fragment_header_major_version")?;
                cursor.u8_named("fragment_header_minor_version")?;
                cursor.u8_named("fragment_header_flags")?;
            }
            0x07 | 0x47 => sink.cdata(
                cursor
                    .len_prefixed_utf16_string(false, "cdata")?
                    .unwrap_or_else(Utf16LeSlice::empty),
            )?,
            0x08 | 0x48 => sink.char_ref(cursor.u16_named("char_ref")?)?,
            _ => {
                return Err(DeserializationError::InvalidToken {
                    value: token,
                    offset: cursor.position(),
                }
                .into());
            }
        }
    }
    Ok(())
}

/// Template definition header stored in the chunk template table.
#[derive(Debug)]
pub(crate) struct TemplateHeader {
    pub(crate) guid: [u8; 16],
    /// Includes the fragment header, element and end of file token; excludes
    /// this header.
    pub(crate) data_size: u32,
}

pub(crate) fn read_template_header(cursor: &mut ByteCursor<'_>) -> Result<TemplateHeader> {
    let _next_template_offset = cursor.u32_named("next_template_offset")?;
    let guid = cursor.array::<16>("template_guid")?;
    let data_size = cursor.u32_named("template_data_size")?;
    Ok(TemplateHeader { guid, data_size })
}

/// Template instance payload parsed into substitution values.
///
/// This avoids allocating legacy token wrappers for every substitution. The values are parsed
/// directly. `EvtxRecord::template_instances` returns these.
#[derive(Debug, PartialOrd, PartialEq, Clone)]
pub struct BinXmlTemplateValues<'a> {
    pub template_id: u32,
    pub template_def_offset: ChunkOffset,
    pub template_guid: Option<Guid>,
    pub values: Vec<BinXmlValue<'a>>,
}

/// Descriptor for a template substitution value payload.
#[derive(Debug, PartialOrd, PartialEq, Eq, Clone)]
struct TemplateValueDescriptor {
    size: u16,
    value_type: BinXmlValueType,
}

/// BinXML stream token bytes (MS-EVEN6 §2.2.3.1).
pub(crate) mod token {
    pub(crate) const EOF: u8 = 0x00;
    pub(crate) const OPEN_START_ELEMENT: u8 = 0x01;
    pub(crate) const OPEN_START_ELEMENT_WITH_ATTRIBUTES: u8 = 0x41;
    pub(crate) const CLOSE_START_ELEMENT: u8 = 0x02;
    pub(crate) const CLOSE_EMPTY_ELEMENT: u8 = 0x03;
    pub(crate) const CLOSE_ELEMENT: u8 = 0x04;
    pub(crate) const VALUE: u8 = 0x05;
    pub(crate) const ATTRIBUTE: u8 = 0x06;
    pub(crate) const CDATA: u8 = 0x07;
    pub(crate) const CHAR_REF: u8 = 0x08;
    pub(crate) const ENTITY_REF: u8 = 0x09;
    pub(crate) const PI_TARGET: u8 = 0x0a;
    pub(crate) const PI_DATA: u8 = 0x0b;
    pub(crate) const TEMPLATE_INSTANCE: u8 = 0x0c;
    pub(crate) const NORMAL_SUBSTITUTION: u8 = 0x0d;
    pub(crate) const OPTIONAL_SUBSTITUTION: u8 = 0x0e;
    pub(crate) const FRAGMENT_HEADER: u8 = 0x0f;
    /// The flag that the value, attribute, CDATA, character and entity reference tokens (and
    /// the element start, as [`OPEN_START_ELEMENT_WITH_ATTRIBUTES`]) carry when more of the
    /// same follows.
    pub(crate) const MORE: u8 = 0x40;
}

/// Offset of the `TemplateInstance` token's body when `bytes` is a (possibly
/// fragment-wrapped) single-instance stream; `None` for any other shape.
///
/// The fragment-header form requires at least one byte after the instance
/// token, matching the legacy shape check.
pub(crate) const fn single_instance_offset(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [
            token::FRAGMENT_HEADER,
            _,
            _,
            _,
            token::TEMPLATE_INSTANCE,
            _,
            ..,
        ] => Some(5),
        [token::TEMPLATE_INSTANCE, ..] => Some(1),
        _ => None,
    }
}

/// Whether a BinXML value's `stream` opens an element first, after a fragment header if it
/// has one. A stream that builds at all then builds at least that element; any other stream
/// may build nothing, and a value that builds nothing is NULL (`validate_tpl_instance`).
pub(crate) const fn starts_with_element(stream: &[u8]) -> bool {
    matches!(
        stream,
        [
            token::OPEN_START_ELEMENT | token::OPEN_START_ELEMENT_WITH_ATTRIBUTES,
            ..
        ] | [
            token::FRAGMENT_HEADER,
            _,
            _,
            _,
            token::OPEN_START_ELEMENT | token::OPEN_START_ELEMENT_WITH_ATTRIBUTES,
            ..
        ]
    )
}

/// Whether a single-instance `stream` whose instance parsed `consumed` bytes
/// ends there: the rest is empty or starts with EOF. `None` when the instance
/// read past the end of `stream`.
pub(crate) fn ends_stream(stream: &[u8], consumed: usize) -> Option<bool> {
    stream
        .get(consumed..)
        .map(|rest| matches!(rest, [] | [token::EOF, ..]))
}

/// Parsed header of a `TemplateInstance` token body (after the `0x0c` token),
/// with any inline template definition skipped so the cursor rests at the
/// substitution descriptor table.
#[derive(Debug)]
pub(crate) struct TemplateInstanceHeader {
    pub(crate) template_id: u32,
    pub(crate) def_offset: u32,
    pub(crate) inline_guid: Option<Guid>,
    pub(crate) num_substitutions: u32,
}

/// Read a `TemplateInstance` header and skip any inline template definition.
pub(crate) fn read_template_instance_header(
    cursor: &mut ByteCursor<'_>,
) -> Result<TemplateInstanceHeader> {
    let _ = cursor.u8()?;
    let template_id = cursor.u32()?;
    let def_offset = cursor.u32()?;
    let mut inline_guid = None;

    // Need to skip over the template data.
    if (cursor.position() as u32) == def_offset {
        let template_header = read_template_header(cursor)?;
        inline_guid = Some(Guid::from_bytes(template_header.guid));
        cursor.set_pos_u64(
            cursor.position() + u64::from(template_header.data_size),
            "Skip cached template",
        )?;
    }

    let num_substitutions = cursor.u32()?;
    Ok(TemplateInstanceHeader {
        template_id,
        def_offset,
        inline_guid,
        num_substitutions,
    })
}

/// Read a `TemplateInstance` and parse its substitution values directly into `values`, an empty
/// list. An instance has at most one value for each 4 bytes after its header.
pub(crate) fn read_template_values_cursor<'a, V: From<BinXmlValue<'a>>>(
    cursor: &mut ByteCursor<'a>,
    ansi_codec: AnsiCodec,
    arena: &'a Bump,
    values: &mut impl List<V>,
) -> Result<TemplateInstanceHeader> {
    trace!("TemplateInstance at {}", cursor.position());

    let header = read_template_instance_header(cursor)?;
    let descriptor_start = cursor.pos();
    // Validate complete entries in place. Stopping at the first invalid
    // or partial entry preserves the order and offsets of field errors.
    let count = header.num_substitutions as usize;
    let table = cursor.buf()[descriptor_start..].as_chunks::<4>().0;
    let available = &table[..table.len().min(count)];
    let checked = available
        .iter()
        .position(|d| BinXmlValueType::from_u8(d[2]).is_none())
        .unwrap_or(available.len());
    cursor.set_pos(descriptor_start + checked * 4, "descriptor table")?;
    for _ in checked..count {
        let _ = cursor.u16()?;
        BinXmlValueType::from_cursor(cursor)?;
        let _ = cursor.u8()?;
    }
    values.reserve_exact(available.len());
    for &[lo, hi, ty, _] in available {
        let descriptor = TemplateValueDescriptor {
            size: u16::from_le_bytes([lo, hi]),
            value_type: BinXmlValueType::from_u8(ty).expect("validated descriptor type"),
        };
        let position_before_reading_value = cursor.position();
        trace!(
            "Offset `0x{offset:08x} ({offset})`: Substitution: {substitution:?}",
            offset = position_before_reading_value,
            substitution = descriptor.value_type,
        );
        let expected_position = position_before_reading_value + u64::from(descriptor.size);

        // A deleted substitution can occupy bytes even though it has no value.
        if descriptor.value_type == BinXmlValueType::NullType {
            trace!("\t Skipping `NullType` descriptor");
            cursor.set_pos_u64(expected_position, "NullType Descriptor")?;
            values.push(BinXmlValue::NullType.into());
            continue;
        }
        let mut value = BinXmlValue::deserialize_value_type_cursor_in(
            &descriptor.value_type,
            cursor,
            Some(descriptor.size),
            ansi_codec,
            arena,
        )?;

        trace!("\t {:?}", value);
        let current_position = cursor.position();

        match current_position.cmp(&expected_position) {
            Ordering::Equal => {}
            Ordering::Greater if descriptor.size == 0 => {
                // A value of a type with a width that has no bytes is no value, as a string,
                // an array or a BinXML fragment with none is. What was read was the next
                // value's.
                value = BinXmlValue::NullType;
                cursor.set_pos_u64(expected_position, "empty template value")?;
            }
            Ordering::Greater => {
                // The value took more bytes than are its own: the rest were the next values'.
                // It isn't what its descriptor says.
                return Err(DeserializationError::Truncated {
                    what: "template value",
                    offset: position_before_reading_value,
                    need: (current_position - position_before_reading_value) as usize,
                    have: usize::from(descriptor.size),
                });
            }
            Ordering::Less => {
                // This sometimes occurs with dirty samples, but it's usually still possible
                // to recover the rest of the record: the next value starts after this one's
                // bytes.
                warn!(
                    "Read incorrect amount of data, cursor position is at {}, but should have ended up at {}, last descriptor was {:?}.",
                    current_position, expected_position, &descriptor
                );
                cursor.set_pos_u64(expected_position, "Broken record")?;
            }
        }
        values.push(value.into());
    }

    Ok(header)
}

pub(crate) fn read_processing_instruction_data_cursor<'a>(
    cursor: &mut ByteCursor<'a>,
) -> Result<Utf16LeSlice<'a>> {
    trace!(
        "Offset `0x{:08x}` - ProcessingInstructionTarget",
        cursor.position(),
    );

    let data = cursor
        .len_prefixed_utf16_string(false, "pi_data")?
        .unwrap_or_else(Utf16LeSlice::empty);
    trace!("PIData - {} chars", data.num_chars());
    Ok(data)
}

/// Read a substitution descriptor (index + validated value type), returning the index.
pub(crate) fn read_substitution_descriptor_cursor(cursor: &mut ByteCursor<'_>) -> Result<u16> {
    trace!(
        "Offset `0x{:08x}` - SubstitutionDescriptor",
        cursor.position()
    );
    let substitution_index = cursor.u16()?;
    BinXmlValueType::from_cursor(cursor)?;
    Ok(substitution_index)
}

/// The DependencyId of an element without a dependency.
const NO_DEPENDENCY: u16 = 0xffff;

/// Read an element start header and return its name offset and, in a template definition, its
/// DependencyId (`None` for none).
pub(crate) fn read_open_start_element_cursor(
    cursor: &mut ByteCursor<'_>,
    has_attributes: bool,
    has_dependency_identifier: bool,
    inline_names: bool,
) -> Result<(ChunkOffset, Option<u16>)> {
    trace!(
        "Offset `0x{:08x}` - OpenStartElement<has_attributes={}, has_dependency_identifier={}>",
        cursor.position(),
        has_attributes,
        has_dependency_identifier
    );

    // Element start headers come in (at least) two variants:
    // - Template definitions: include a dependency identifier (u16)
    // - Direct record elements / nested BinXML (substitution value type 0x21): omit it
    let dependency = if has_dependency_identifier {
        let id = cursor.u16_named("open_start_element_dependency_identifier")?;
        (id != NO_DEPENDENCY).then_some(id)
    } else {
        None
    };

    let _data_size = cursor.u32_named("open_start_element_data_size")?;
    let name = read_name_ref(cursor, inline_names)?;

    if has_attributes {
        let _attribute_list_data_size =
            cursor.u32_named("open_start_element_attribute_list_data_size")?;
    }

    Ok((name, dependency))
}

#[cfg(test)]
mod tests {
    use super::*;
    use encoding_rs::WINDOWS_1252;

    #[test]
    fn oversized_token_window_reports_truncation() {
        struct Ignore;
        impl TokenSink<'_> for Ignore {}
        let bump = Bump::new();
        let src = Stream {
            data: &[0, 2],
            chunk: None,
            ansi_codec: WINDOWS_1252,
            bump: &bump,
        };
        let err = walk_tokens(src, 1, usize::MAX, false, &mut Ignore).unwrap_err();
        assert!(matches!(
            err,
            crate::err::EvtxError::DeserializationError(DeserializationError::Truncated {
                what: "u8",
                offset: 2,
                need: 1,
                have: 0
            })
        ));
    }

    #[test]
    fn truncated_fragment_headers_keep_field_errors() {
        struct Ignore;
        impl TokenSink<'_> for Ignore {}
        let bump = Bump::new();
        let bytes = [0x0f, 1, 1];
        for (i, what) in [
            "fragment_header_major_version",
            "fragment_header_minor_version",
            "fragment_header_flags",
        ]
        .into_iter()
        .enumerate()
        {
            let data = &bytes[..i + 1];
            let src = Stream {
                data,
                chunk: None,
                ansi_codec: WINDOWS_1252,
                bump: &bump,
            };
            let err = walk_tokens(src, 0, data.len(), false, &mut Ignore).unwrap_err();
            let crate::err::EvtxError::DeserializationError(DeserializationError::Truncated {
                what: actual,
                offset,
                need: 1,
                have: 0,
            }) = err
            else {
                panic!("unexpected error: {err:?}")
            };
            assert_eq!(actual, what);
            assert_eq!(offset, (i + 1) as u64);
        }
    }

    #[test]
    fn descriptor_errors_precede_value_errors() {
        // No padding, or a complete descriptor with an unknown type. On
        // either path the error must precede the first value's truncation.
        for (ty, padding) in [(0xff, false), (0xff, true), (0x04, false)] {
            let mut bytes = vec![0; 9];
            bytes.extend_from_slice(&2u32.to_le_bytes());
            bytes.extend_from_slice(&[8, 0, 0x11, 0]);
            bytes.extend_from_slice(&[1, 0, ty]);
            if padding {
                bytes.push(0);
            }
            let bump = Bump::new();
            let mut cursor = ByteCursor::with_pos(&bytes, 0).unwrap();
            let mut values: Vec<BinXmlValue> = Vec::new();
            let error = read_template_values_cursor(&mut cursor, WINDOWS_1252, &bump, &mut values)
                .unwrap_err();
            assert_eq!(cursor.pos(), 20);
            if ty == 0xff {
                assert!(matches!(
                    error,
                    DeserializationError::InvalidValueVariant {
                        value: 0xff,
                        offset: 20
                    }
                ));
            } else {
                assert!(matches!(
                    error,
                    DeserializationError::Truncated {
                        offset: 20,
                        need: 1,
                        have: 0,
                        ..
                    }
                ));
            }
        }
    }

    #[test]
    fn deleted_value_skips_its_own_bytes() {
        let mut bytes = vec![0; 9];
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&[2, 0, 0, 0, 1, 0, 4, 0]);
        bytes.extend_from_slice(&[0xaa, 0xbb, 42]);
        let bump = Bump::new();
        let mut cursor = ByteCursor::with_pos(&bytes, 0).unwrap();
        let mut values: Vec<BinXmlValue> = Vec::new();
        read_template_values_cursor(&mut cursor, WINDOWS_1252, &bump, &mut values).unwrap();
        assert!(matches!(
            values.as_slice(),
            [BinXmlValue::NullType, BinXmlValue::UInt8Type(42)]
        ));
        assert_eq!(cursor.pos(), bytes.len());

        let mut short = ByteCursor::with_pos(&bytes[..22], 0).unwrap();
        values.clear();
        let error =
            read_template_values_cursor(&mut short, WINDOWS_1252, &bump, &mut values).unwrap_err();
        assert!(matches!(
            error,
            DeserializationError::OutOfBounds {
                what: "NullType Descriptor",
                offset: 23,
                len: 22
            }
        ));
        assert_eq!(short.pos(), 21);
    }
}
