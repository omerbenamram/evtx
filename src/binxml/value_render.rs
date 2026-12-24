//! Shared value-to-text rendering for BinXML values.
//!
//! The JSON and XML IR renderers both need to serialize `BinXmlValue` payloads
//! into their textual representation (numbers, GUIDs, timestamps, hex bytes,
//! comma-delimited arrays, etc.). This module centralizes that logic so both
//! renderers stay in sync and avoid allocating intermediate `String`s.

use crate::binxml::value_variant::{BinXmlValue, SidRef, for_each_expandable_array, value_ty};
use crate::err::{EvtxError, Result};
use crate::utils::Utf16LeSlice;
use crate::utils::bytes::le;
use crate::utils::windows::{DateTimeFields, FileTime, SysTime};
use zmij::Buffer as ZmijBuffer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StringEscapeMode {
    /// Escape string content for embedding inside a JSON string literal
    /// (no surrounding quotes).
    Json,
    /// Escape string content for embedding in XML text/attribute contexts.
    Xml { in_attribute: bool },
    /// The string as it is, for text that isn't going into a document.
    Plain,
}

#[cfg(test)]
impl StringEscapeMode {
    pub(super) const ALL: [Self; 4] = [
        Self::Json,
        Self::Xml { in_attribute: true },
        Self::Xml {
            in_attribute: false,
        },
        Self::Plain,
    ];
}

/// Stateful BinXmlValue formatter (owns reusable scratch buffers).
#[derive(Default)]
pub(crate) struct ValueRenderer {
    float_buf: ZmijBuffer,
}

macro_rules! render_array_arms {
    ($self:ident, $writer:ident, $value:ident, $mode:ident ; $( $array:ident => $scalar:ident ),* $(,)?) => {
        match $value {
            $(BinXmlValue::$array(items) => {
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        $writer.push(b',');
                    }
                    $self
                        .try_write_expandable_scalar($writer, &BinXmlValue::$scalar(*item), $mode)
                        .expect("expandable array scalar item")?;
                }
                Ok(())
            })*
            other => Err(EvtxError::Unimplemented {
                name: format!("value formatting for {:?}", other),
            }),
        }
    };
}

impl ValueRenderer {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn write_json_value_text(
        &mut self,
        writer: &mut Vec<u8>,
        value: &BinXmlValue<'_>,
    ) -> Result<()> {
        self.write_value_text(writer, value, StringEscapeMode::Json)
    }

    pub(crate) fn write_xml_value_text(
        &mut self,
        writer: &mut Vec<u8>,
        value: &BinXmlValue<'_>,
        in_attribute: bool,
    ) -> Result<()> {
        self.write_value_text(writer, value, StringEscapeMode::Xml { in_attribute })
    }

    pub(crate) fn write_value_text(
        &mut self,
        writer: &mut Vec<u8>,
        value: &BinXmlValue<'_>,
        string_mode: StringEscapeMode,
    ) -> Result<()> {
        if let Some(res) = self.try_write_expandable_scalar(writer, value, string_mode) {
            return res;
        }
        match value {
            BinXmlValue::NullType => {}
            BinXmlValue::BinaryType(bytes) => self.write_hex_bytes_upper(writer, bytes),
            BinXmlValue::SizeTType(v) => write_uint(writer, *v as u64),
            BinXmlValue::EvtHandle | BinXmlValue::BinXmlType(_) | BinXmlValue::EvtXml => {
                return Err(EvtxError::FailedToCreateRecordModel(
                    "unsupported BinXML value in renderer",
                ));
            }
            other => return self.write_array_value(writer, other, string_mode),
        }
        Ok(())
    }

    #[cold]
    fn write_array_value(
        &mut self,
        writer: &mut Vec<u8>,
        value: &BinXmlValue<'_>,
        string_mode: StringEscapeMode,
    ) -> Result<()> {
        for_each_expandable_array!(render_array_arms(self, writer, value, string_mode))
    }

    /// Format one of the 19 scalar variants that also have an expandable `*ArrayType` counterpart,
    /// returning `None` for non-expandable or array variants.
    #[inline(always)]
    fn try_write_expandable_scalar(
        &mut self,
        writer: &mut Vec<u8>,
        value: &BinXmlValue<'_>,
        string_mode: StringEscapeMode,
    ) -> Option<Result<()>> {
        match value {
            BinXmlValue::StringType(s) => self.write_utf16_escaped(writer, *s, string_mode),
            BinXmlValue::AnsiStringType(s) => self.write_str_escaped(writer, s, string_mode),
            BinXmlValue::Int8Type(v) => write_int(writer, i64::from(*v)),
            BinXmlValue::UInt8Type(v) => write_uint(writer, u64::from(*v)),
            BinXmlValue::Int16Type(v) => write_int(writer, i64::from(*v)),
            BinXmlValue::UInt16Type(v) => write_uint(writer, u64::from(*v)),
            BinXmlValue::Int32Type(v) => write_int(writer, i64::from(*v)),
            BinXmlValue::UInt32Type(v) => write_uint(writer, u64::from(*v)),
            BinXmlValue::Int64Type(v) => write_int(writer, *v),
            BinXmlValue::UInt64Type(v) => write_uint(writer, *v),
            BinXmlValue::Real32Type(v) => self.write_float(writer, *v),
            BinXmlValue::Real64Type(v) => self.write_float(writer, *v),
            BinXmlValue::BoolType(v) => {
                writer.extend_from_slice(if *v { b"true" } else { b"false" })
            }
            BinXmlValue::GuidType(guid) => self.write_guid(writer, guid),
            BinXmlValue::FileTimeType(ft) => self.write_datetime(writer, ft.fields()),
            BinXmlValue::SysTimeType(st) => self.write_datetime(writer, st.fields()),
            BinXmlValue::SidType(sid) => self.write_sid(writer, sid),
            BinXmlValue::HexInt32Type(v) => {
                self.write_hex_prefixed_u64_lower(writer, u64::from(*v))
            }
            BinXmlValue::HexInt64Type(v) => self.write_hex_prefixed_u64_lower(writer, *v),
            _ => return None,
        }
        Some(Ok(()))
    }

    /// Write a substitution value's text directly from its raw chunk bytes
    /// (compiled-template path). Mirrors `deserialize_value_type_cursor_in` +
    /// `write_value_text` for the scalar types the compiled pre-flight admits;
    /// the pre-flight guarantees sizes match (so the `expect`s are unreachable).
    ///
    /// `bytes` is exactly the descriptor-sized value window. `decoded_ansi` is
    /// the pre-decoded ANSI payload for `value_ty::ANSI_STRING` (pre-flight).
    ///
    /// Always inlined, because `exec` and `Plan::replay` call it for every value. Left to the
    /// compiler, a profile-guided build keeps this function out of `exec`, and a dump then runs
    /// 6% more instructions.
    #[inline(always)]
    pub(crate) fn write_raw_value_text(
        &mut self,
        writer: &mut Vec<u8>,
        ty: u8,
        bytes: &[u8],
        decoded_ansi: Option<&str>,
        mode: StringEscapeMode,
    ) -> Result<()> {
        match ty {
            // BIN_XML is only reachable for empty payloads (non-empty BinXml
            // classifies as an element); mirrors the NullType conversion.
            value_ty::NULL | value_ty::BIN_XML => {}
            // Only raw strings still need a NUL scan. Fold it into the
            // ASCII check here to avoid reading short values twice.
            value_ty::UTF16_STRING => match short_unescaped_ascii(bytes) {
                Some((text, len)) => put_short(writer, &text, len),
                None => self.write_utf16_escaped(writer, Utf16LeSlice::until_nul(bytes), mode),
            },
            value_ty::ANSI_STRING => {
                self.write_str_escaped(writer, decoded_ansi.unwrap_or(""), mode)
            }
            value_ty::INT8 => write_int(writer, i64::from(bytes[0] as i8)),
            value_ty::UINT8 => write_uint(writer, u64::from(bytes[0])),
            value_ty::INT16 => write_int(writer, i64::from(i16::from_le_bytes(le(bytes)))),
            value_ty::UINT16 => write_uint(writer, u64::from(u16::from_le_bytes(le(bytes)))),
            value_ty::INT32 => write_int(writer, i64::from(i32::from_le_bytes(le(bytes)))),
            value_ty::UINT32 => write_uint(writer, u64::from(u32::from_le_bytes(le(bytes)))),
            value_ty::INT64 => write_int(writer, i64::from_le_bytes(le(bytes))),
            value_ty::UINT64 => write_uint(writer, u64::from_le_bytes(le(bytes))),
            value_ty::REAL32 => self.write_float(writer, f32::from_le_bytes(le(bytes))),
            value_ty::REAL64 => self.write_float(writer, f64::from_le_bytes(le(bytes))),
            value_ty::BOOL => {
                // Mirrors the decoder: non-0/1 values are kept as integers.
                match i32::from_le_bytes(le(bytes)) {
                    0 => writer.extend_from_slice(b"false"),
                    1 => writer.extend_from_slice(b"true"),
                    raw => write_int(writer, i64::from(raw)),
                }
            }
            value_ty::BINARY => self.write_hex_bytes_upper(writer, bytes),
            value_ty::GUID => self.write_guid(writer, bytes.try_into().expect("guid size")),
            // SizeT renders as HexInt of its width.
            value_ty::SIZE_T if bytes.len() == 4 => {
                self.write_hex_prefixed_u64_lower(writer, u64::from(u32::from_le_bytes(le(bytes))))
            }
            value_ty::SIZE_T => {
                self.write_hex_prefixed_u64_lower(writer, u64::from_le_bytes(le(bytes)))
            }
            value_ty::FILETIME => {
                self.write_datetime(writer, FileTime(u64::from_le_bytes(le(bytes))).fields())
            }
            value_ty::SYSTIME => {
                self.write_datetime(writer, SysTime::from_bytes(&le(bytes)).fields())
            }
            value_ty::SID => self.write_sid(writer, &SidRef::new(bytes)),
            value_ty::HEX_INT32 => {
                self.write_hex_prefixed_u64_lower(writer, u64::from(u32::from_le_bytes(le(bytes))))
            }
            value_ty::HEX_INT64 => {
                self.write_hex_prefixed_u64_lower(writer, u64::from_le_bytes(le(bytes)))
            }
            _ => {
                return Err(EvtxError::FailedToCreateRecordModel(
                    "unsupported raw value type in compiled renderer",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn write_utf16_escaped(
        &mut self,
        writer: &mut Vec<u8>,
        value: Utf16LeSlice<'_>,
        mode: StringEscapeMode,
    ) {
        let bytes = value.as_bytes();
        let units = bytes.len() / 2;
        if units == 0 {
            return;
        }
        match mode {
            StringEscapeMode::Json => utf16_simd::append_json_utf16le(writer, bytes, units, false),
            StringEscapeMode::Xml { in_attribute } => {
                utf16_simd::append_xml_utf16le(writer, bytes, units, in_attribute)
            }
            StringEscapeMode::Plain => utf16_simd::append_utf16le_raw(writer, bytes, units),
        }
    }

    pub(crate) fn write_str_escaped(
        &mut self,
        writer: &mut Vec<u8>,
        value: &str,
        mode: StringEscapeMode,
    ) {
        match mode {
            StringEscapeMode::Json => self.write_json_escaped_str(writer, value),
            StringEscapeMode::Xml { in_attribute } => {
                self.write_xml_escaped_str(writer, value, in_attribute)
            }
            StringEscapeMode::Plain => writer.extend_from_slice(value.as_bytes()),
        }
    }

    fn write_json_escaped_str(&mut self, writer: &mut Vec<u8>, text: &str) {
        // The escaped characters are ASCII, so they are never part of a longer UTF-8 sequence.
        let is_escaped = |byte: u8| byte < 0x20 || byte == b'"' || byte == b'\\';
        let bytes = text.as_bytes();
        let (blocks, rest) = bytes.as_chunks::<32>();
        let mut last = [b' '; 32];
        last[..rest.len()].copy_from_slice(rest);
        // The text up to `run` is written.
        let mut run = 0;
        for (block_index, block) in blocks.iter().chain([&last]).enumerate() {
            // 1 for each escaped byte. This compiles to vector instructions, and most blocks
            // have none.
            let escaped = block.map(|byte| u8::from(is_escaped(byte)));
            if escaped == [0; 32] {
                continue;
            }
            for (half_index, half) in escaped.as_chunks::<16>().0.iter().enumerate() {
                let mut escaped = u128::from_le_bytes(*half);
                while escaped != 0 {
                    let in_half = escaped.trailing_zeros() as usize / 8;
                    escaped &= escaped - 1;
                    let at = block_index * 32 + half_index * 16 + in_half;
                    writer.extend_from_slice(&bytes[run..at]);
                    writer.push(b'\\');
                    run = at + 1;
                    match bytes[at] {
                        // The character itself follows the backslash: it starts the next run.
                        b'"' | b'\\' => run = at,
                        b'\n' => writer.push(b'n'),
                        b'\r' => writer.push(b'r'),
                        b'\t' => writer.push(b't'),
                        0x08 => writer.push(b'b'),
                        0x0C => writer.push(b'f'),
                        control => writer.extend_from_slice(&[
                            b'u',
                            b'0',
                            b'0',
                            to_hex_digit_lower(control >> 4),
                            to_hex_digit_lower(control & 0x0F),
                        ]),
                    }
                }
            }
        }
        writer.extend_from_slice(&bytes[run..]);
    }

    fn write_xml_escaped_str(&mut self, writer: &mut Vec<u8>, text: &str, in_attribute: bool) {
        // The escaped characters are ASCII, so they are never part of a longer UTF-8 sequence.
        let bytes = text.as_bytes();
        // Characters XML doesn't allow, which Windows writes as `_`: C0 controls other than tab,
        // LF and CR, and U+FFFE and U+FFFF (`EF BF BE`, `EF BF BF`). Rare, so checked first.
        if bytes.iter().any(|&b| b < 0x20 || b == 0xEF) {
            let special = (0..bytes.len()).filter(|&i| match bytes[i] {
                b'&' | b'<' | b'>' => true,
                b'"' | b'\'' => in_attribute,
                b'\t' | b'\n' | b'\r' => false,
                0x00..=0x1F => true,
                0xEF => matches!(bytes.get(i + 1..i + 3), Some([0xBF, 0xBE | 0xBF])),
                _ => false,
            });
            self.write_xml_escaped_at(writer, bytes, special);
        } else if in_attribute {
            let special = bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| matches!(byte, b'&' | b'<' | b'>' | b'"' | b'\''));
            self.write_xml_escaped_at(writer, bytes, special.map(|(i, _)| i));
        } else {
            // `memchr` finds these a lot faster than a loop over the bytes does.
            let special = memchr::memchr3_iter(b'&', b'<', b'>', bytes);
            self.write_xml_escaped_at(writer, bytes, special);
        }
    }

    /// Writes `bytes`, escaping the characters at `special`.
    fn write_xml_escaped_at(
        &mut self,
        writer: &mut Vec<u8>,
        bytes: &[u8],
        special: impl Iterator<Item = usize>,
    ) {
        let mut run = 0;
        for i in special {
            let (escaped, len): (&[u8], usize) = match bytes[i] {
                b'&' => (b"&amp;", 1),
                b'<' => (b"&lt;", 1),
                b'>' => (b"&gt;", 1),
                b'"' => (b"&quot;", 1),
                b'\'' => (b"&apos;", 1),
                0xEF => (b"_", 3), // U+FFFE or U+FFFF
                _ => (b"_", 1),    // a C0 control
            };
            writer.extend_from_slice(&bytes[run..i]);
            writer.extend_from_slice(escaped);
            run = i + len;
        }
        writer.extend_from_slice(&bytes[run..]);
    }

    fn write_hex_bytes_upper(&mut self, writer: &mut Vec<u8>, bytes: &[u8]) {
        let mut buf = [0_u8; 128];
        for chunk in bytes.chunks(buf.len() / 2) {
            let mut n = 0;
            for &b in chunk {
                buf[n] = to_hex_digit(b >> 4);
                buf[n + 1] = to_hex_digit(b & 0x0f);
                n += 2;
            }
            writer.extend_from_slice(&buf[..n]);
        }
    }

    /// Write a GUID as Windows renders it: lowercase hex in braces,
    /// `{d1-d2-d3-d4[0..2]-d4[2..8]}`, with data1-3 little-endian.
    fn write_guid(&mut self, writer: &mut Vec<u8>, bytes: &[u8; 16]) {
        const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
        let mut out = [b'-'; 38];
        out[0] = b'{';
        out[37] = b'}';
        let mut n = 1;
        for (i, &idx) in ORDER.iter().enumerate() {
            if matches!(i, 4 | 6 | 8 | 10) {
                n += 1;
            }
            out[n] = to_hex_digit_lower(bytes[idx] >> 4);
            out[n + 1] = to_hex_digit_lower(bytes[idx] & 0x0f);
            n += 2;
        }
        writer.extend_from_slice(&out);
    }

    /// Write a SID in `S-R-A-S1-..-Sn` form, matching `SidRef`'s `Display`.
    ///
    /// Wire layout: revision, sub-authority count, 48-bit big-endian
    /// `IdentifierAuthority`, then 4-byte little-endian sub-authorities.
    pub(crate) fn write_sid(&mut self, writer: &mut Vec<u8>, sid: &SidRef<'_>) {
        let &[revision, sub_count, a0, a1, a2, a3, a4, a5, ref subs @ ..] = sid.as_bytes() else {
            writer.extend_from_slice(b"S-?");
            return;
        };
        let authority = u64::from_be_bytes([0, 0, a0, a1, a2, a3, a4, a5]);
        writer.extend_from_slice(b"S-");
        write_uint(writer, u64::from(revision));
        writer.push(b'-');
        write_uint(writer, authority);
        for chunk in subs.chunks_exact(4).take(sub_count as usize) {
            writer.push(b'-');
            let sub = u32::from_le_bytes(chunk.try_into().expect("4-byte chunk"));
            write_uint(writer, u64::from(sub));
        }
    }

    fn write_hex_prefixed_u64_lower(&mut self, writer: &mut Vec<u8>, mut value: u64) {
        // The digits, left-aligned after the prefix.
        let len = (16 - value.leading_zeros() as usize / 4).max(1);
        let mut buf = [0_u8; 18];
        buf[0] = b'0';
        buf[1] = b'x';
        for at in (2..2 + len).rev() {
            buf[at] = to_hex_digit_lower((value & 15) as u8);
            value >>= 4;
        }
        put_short(writer, &buf, 2 + len);
    }

    fn write_float<F: zmij::Float>(&mut self, writer: &mut Vec<u8>, value: F) {
        let s = self.float_buf.format(value);
        writer.extend_from_slice(s.as_bytes());
    }

    /// Seven fractional digits, the 100 ns that a FILETIME counts, as Windows renders them.
    fn write_datetime(&mut self, writer: &mut Vec<u8>, dt: DateTimeFields) {
        // Each field is within its digits, so the date, the time and the ticks are three numbers
        // of at most eight digits, and no field carries into the next.
        debug_assert!(dt.within_digits(), "{dt:?}");
        let digits = |value: u32| (eight_digits(u64::from(value)) | ZEROS).to_le_bytes();
        let date = u32::from(dt.year) * 10_000 + u32::from(dt.month) * 100 + u32::from(dt.day);
        let time = u32::from(dt.hour) * 10_000 + u32::from(dt.minute) * 100 + u32::from(dt.second);
        let (date, time, ticks) = (digits(date), digits(time), digits(dt.ticks));
        let mut buf = *b"0000-00-00T00:00:00.0000000Z";
        buf[0..4].copy_from_slice(&date[0..4]);
        buf[5..7].copy_from_slice(&date[4..6]);
        buf[8..10].copy_from_slice(&date[6..8]);
        buf[11..13].copy_from_slice(&time[2..4]);
        buf[14..16].copy_from_slice(&time[4..6]);
        buf[17..19].copy_from_slice(&time[6..8]);
        buf[20..27].copy_from_slice(&ticks[1..8]);
        writer.extend_from_slice(&buf);
    }
}

/// Appends the first `len` bytes of `text`. A copy of a constant size costs a few moves, and one
/// of `len` bytes a call to `memcpy`, so this copies all of `text` and drops the rest. It does
/// that only where `out` has the room for all of `text`, so that it never grows `out` for bytes
/// that it drops.
#[inline(always)]
pub(super) fn put_short<const N: usize>(out: &mut Vec<u8>, text: &[u8; N], len: usize) {
    debug_assert!(len <= N);
    if out.capacity() - out.len() >= N {
        let end = out.len() + len;
        out.extend_from_slice(text);
        out.truncate(end);
    } else {
        put_exact(out, &text[..len.min(N)]);
    }
}

/// Appends `text` where [`put_short`] can't copy ahead. A function of its own, so that the
/// compiler doesn't merge the two copies into one of a length that it doesn't know.
#[cold]
#[inline(never)]
fn put_exact(out: &mut Vec<u8>, text: &[u8]) {
    out.extend_from_slice(text);
}

/// Appends a signed integer in decimal.
#[inline(always)]
fn write_int(out: &mut Vec<u8>, value: i64) {
    if value < 0 {
        out.push(b'-');
    }
    write_uint(out, value.unsigned_abs());
}

/// Appends an unsigned integer in decimal.
#[inline(always)]
pub(crate) fn write_uint(out: &mut Vec<u8>, value: u64) {
    // Many values have a single digit.
    if value < 10 {
        out.push(b'0' + value as u8);
    } else {
        write_digits(out, value);
    }
}

/// The text of eight zeros, which turns the digits of [`eight_digits`] into text.
const ZEROS: u64 = u64::from_le_bytes(*b"00000000");

/// Appends the digits of `value`, which isn't 0, eight at a time.
#[inline(never)]
fn write_digits(out: &mut Vec<u8>, value: u64) {
    const EIGHT_DIGITS: u64 = 100_000_000;
    debug_assert_ne!(value, 0);
    if value >= EIGHT_DIGITS {
        write_digits(out, value / EIGHT_DIGITS);
        let text = eight_digits(value % EIGHT_DIGITS) | ZEROS;
        out.extend_from_slice(&text.to_le_bytes());
        return;
    }
    // Counted from the value and not from its digits: what is written after this number waits
    // for the length, and would wait for the multiplications of the digits too.
    let highest_bit = 31 - (value as u32).leading_zeros();
    let len = ((value + DIGIT_COUNT[highest_bit as usize]) >> 32) as usize;
    let text = eight_digits(value) | ZEROS;
    // The leading zeros are the lowest bytes.
    put_short(out, &(text >> (8 * (8 - len))).to_le_bytes(), len);
}

/// For each highest bit `i` of a number: `(n + DIGIT_COUNT[i]) >> 32` is the number of decimal
/// digits of an `n` below 2^32 that isn't 0.
///
/// The numbers from 2^i to 2^(i+1) have the same number of digits `d`, or the larger of them
/// have one more, from the power of ten `p` on. Adding `d << 32` gives the first, and adding
/// `((d + 1) << 32) - p` gives the second: the sum reaches `(d + 1) << 32` when `n` reaches `p`.
const DIGIT_COUNT: [u64; 32] = {
    let mut table = [0; 32];
    let mut i = 0;
    while i < 32 {
        // The digits of 2^i, and the first number with one more.
        let digits = (1_u64 << i).ilog10() as u64 + 1;
        let power = 10_u64.pow(digits as u32);
        table[i] = if power < 1 << (i + 1) {
            ((digits + 1) << 32) - power
        } else {
            digits << 32
        };
        i += 1;
    }
    table
};

/// The eight digits of `value`, which has no more, one in each byte, the first in the lowest.
#[inline(always)]
fn eight_digits(value: u64) -> u64 {
    debug_assert!(value < 100_000_000);
    // Splits the value into two numbers of four digits, those into four of two, and those into
    // eight digits. The numbers are side by side in one word, so that one multiplication divides
    // them all: `n * 10_486 >> 20` is `n / 100` for four digits, and `n * 103 >> 10` is `n / 10`
    // for two. 10_486 is 2^20 / 100 rounded up, and 103 is 2^10 / 10 rounded up.
    //
    // A product stays in the field of its number: 9_999 * 10_486 is less than 2^27, and
    // 99 * 103 less than 2^14. The shift brings low bits of the next field into each field, so
    // the mask keeps the quotient alone: seven bits for at most 99, then four for at most 9.
    let first = value / 10_000;
    let fours = first | (value - first * 10_000) << 32;
    let first = (fours * 10_486 >> 20) & 0x7f_0000_007f;
    let twos = first | (fours - first * 100) << 16;
    let first = (twos * 103 >> 10) & 0xf_000f_000f_000f;
    first | (twos - first * 10) << 8
}

/// Maximum input size of the short ASCII path, in UTF-16LE bytes.
pub(super) const SHORT_ASCII_BYTES: usize = 16;

/// Return the text before the first NUL and its length for short UTF-16LE
/// strings that need no escaping in either XML or JSON.
#[inline(always)]
fn short_unescaped_ascii(bytes: &[u8]) -> Option<([u8; SHORT_ASCII_BYTES / 2], usize)> {
    // Reject bytes outside printable ASCII and any character that either format escapes.
    const REJECT: [u8; 256] = {
        let mut table = [1; 256];
        let mut b = b' ';
        while b <= b'~' {
            table[b as usize] = matches!(b, b'"' | b'\'' | b'&' | b'<' | b'>' | b'\\') as u8;
            b += 1;
        }
        table
    };

    if bytes.len() > SHORT_ASCII_BYTES {
        return None;
    }
    let units = bytes.as_chunks::<2>().0;
    let mut text = [0; SHORT_ASCII_BYTES / 2];
    let mut len = units.len();
    // Check the accumulated flag even when the loop stops at NUL. Any earlier
    // nonzero high byte or rejected low byte still requires the escaping writer.
    let mut rejected = 0;
    for (i, &[lo, hi]) in units.iter().enumerate() {
        if (lo | hi) == 0 {
            len = i;
            break;
        }
        rejected |= hi | REJECT[usize::from(lo)];
        text[i] = lo;
    }
    (rejected == 0).then_some((text, len))
}

fn to_hex_digit(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'A' + (value - 10),
    }
}

fn to_hex_digit_lower(value: u8) -> u8 {
    match value {
        0..=9 => b'0' + value,
        _ => b'a' + (value - 10),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escapes_utf8_text() {
        let assert_escaped = |text: &str| {
            let mut out = b"before".to_vec();
            ValueRenderer::new().write_str_escaped(&mut out, text, StringEscapeMode::Json);
            let quoted = serde_json::to_string(text).unwrap();
            let expected = format!("before{}", &quoted[1..quoted.len() - 1]);
            assert_eq!(String::from_utf8(out).unwrap(), expected, "{text:?}");
        };
        assert_escaped("");
        // Every ASCII character, and some longer ones, at each place around the ends of a block of 32.
        for ch in ('\0'..='\x7f').chain("é日😀\u{2028}\u{ffff}".chars()) {
            for before in (0..36).chain(60..68) {
                let before = "a".repeat(before);
                assert_escaped(&format!("{before}{ch}"));
                assert_escaped(&format!("{before}{ch}{ch}b"));
                assert_escaped(&format!("{before}{ch}{before}{ch}"));
            }
        }
    }

    #[test]
    fn xml_escapes_utf8_text() {
        let escape = |text: &str, in_attribute: bool| {
            let mut out = Vec::new();
            ValueRenderer::new().write_str_escaped(
                &mut out,
                text,
                StringEscapeMode::Xml { in_attribute },
            );
            String::from_utf8(out).unwrap()
        };
        let text = "<a & \"b\"> 'c' ünï 日本 😀";
        assert_eq!(escape(text, false), "&lt;a &amp; \"b\"&gt; 'c' ünï 日本 😀");
        assert_eq!(
            escape(text, true),
            "&lt;a &amp; &quot;b&quot;&gt; &apos;c&apos; ünï 日本 😀"
        );
        assert_eq!(escape("plain", false), "plain");
        assert_eq!(escape("", true), "");
        // Characters XML doesn't allow become `_`, as Windows writes them.
        assert_eq!(escape("A\u{1}\u{1f}B\t\n\r", false), "A__B\t\n\r");
        assert_eq!(
            escape("x\u{fffe}\u{ffff}y \u{fffd}\u{ff01}\u{efbf} <'\0", true),
            "x__y \u{fffd}\u{ff01}\u{efbf} &lt;&apos;_"
        );
    }

    /// Check that the raw UTF-16 value path writes `units` as the escaping writer does in
    /// every mode, up to the first NUL.
    fn assert_raw_utf16_matches_escaped(units: &[u16]) {
        let bytes: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        let nul = units.iter().position(|&u| u == 0).unwrap_or(units.len());
        for mode in StringEscapeMode::ALL {
            let (mut raw, mut escaped) = (Vec::new(), Vec::new());
            let mut renderer = ValueRenderer::new();
            renderer
                .write_raw_value_text(&mut raw, value_ty::UTF16_STRING, &bytes, None, mode)
                .unwrap();
            let slice = Utf16LeSlice::new(&bytes, nul);
            renderer.write_utf16_escaped(&mut escaped, slice, mode);
            assert_eq!(raw, escaped, "{units:x?} in {mode:?}");
        }
    }

    #[test]
    fn raw_utf16_strings_render_as_the_escaping_writers_do() {
        // Exercise every table entry. The low byte of 0x141 looks like 'A'
        // and the low byte of 0x2000 looks like NUL.
        let specials = (0..0x100).chain([0x100, 0x141, 0x2000, 0x4e2d, 0xd83d, 0xfffe]);
        for special in specials {
            // 8 units is the longest string of the short path, and 9 the shortest past it.
            for len in 1..=10 {
                for at in [0, len / 2, len - 1] {
                    let mut units: Vec<u16> = (0..len).map(|i| u16::from(b'a') + i).collect();
                    units[usize::from(at)] = special;
                    assert_raw_utf16_matches_escaped(&units);
                }
            }
        }
    }

    #[test]
    fn raw_utf16_strings_stop_at_nul_before_or_after_a_rejected_unit() {
        // A rejected unit matters only if it precedes the first NUL.
        let rejected = [
            u16::from(b'"'),
            u16::from(b'\''),
            u16::from(b'&'),
            u16::from(b'<'),
            u16::from(b'>'),
            u16::from(b'\\'),
            0x1f,
            0x7f,
            0x80,
            0x141,
            0x2000,
        ];
        for unit in rejected {
            for at in 0..8 {
                for nul in (0..8).filter(|&nul| nul != at) {
                    let mut units = [u16::from(b'a'); 8];
                    units[at] = unit;
                    units[nul] = 0;
                    let bytes = units.map(u16::to_le_bytes);
                    assert_eq!(
                        short_unescaped_ascii(bytes.as_flattened()).is_some(),
                        nul < at
                    );
                    assert_raw_utf16_matches_escaped(&units);
                }
            }
        }
    }

    #[test]
    fn unsigned_integers_have_the_digits_of_std() {
        let check = |value: u64| {
            let mut out = b"x".to_vec();
            write_uint(&mut out, value);
            assert_eq!(String::from_utf8(out).unwrap(), format!("x{value}"));
        };
        // Each number of four digits, in both halves of eight digits and of the eight before.
        for four in 0..10_000 {
            for unit in [1, 10_001, 100_010_001, 1_000_100_010_001] {
                check(four * unit);
            }
        }
        for digits in 0..20 {
            let power = 10_u64.pow(digits);
            for value in [power - 1, power, power + 1] {
                check(value);
            }
        }
        check(u64::MAX);
        // `write_uint` writes a single digit itself.
        for digit in 1..10 {
            let mut out = Vec::new();
            write_digits(&mut out, digit);
            assert_eq!(String::from_utf8(out).unwrap(), digit.to_string());
        }
    }

    #[test]
    fn the_digit_count_is_right_at_each_edge() {
        // The first and the last number of each highest bit, and each power of ten with the
        // number before it. `write_digits` never asks for the highest bits, which only numbers of
        // nine and ten digits have.
        let bits = (0..32).flat_map(|bit| [1_u64 << bit, (2_u64 << bit) - 1]);
        let tens = (1..10).flat_map(|digits| [10_u64.pow(digits) - 1, 10_u64.pow(digits)]);
        for value in bits.chain(tens) {
            let digits = (value + DIGIT_COUNT[value.ilog2() as usize]) >> 32;
            assert_eq!(digits as usize, value.to_string().len(), "{value}");
        }
    }

    #[test]
    fn a_short_copy_writes_only_what_was_asked_for() {
        // The sizes that the numbers, the short strings and the hex values copy, with room for
        // all of the text, for a part of it and for none. A second write must follow the first.
        fn check<const N: usize>() {
            let text: [u8; N] = std::array::from_fn(|i| b'a' + i as u8);
            for len in 0..=N {
                for spare in [0, 1, len, N - 1, N, N + 1, 2 * N] {
                    let mut out = Vec::with_capacity(1 + spare);
                    out.push(b'<');
                    let (ptr, cap) = (out.as_ptr(), out.capacity());
                    put_short(&mut out, &text, len);
                    assert_eq!(out, [b"<", &text[..len]].concat());
                    if 1 + len <= cap {
                        assert_eq!((out.as_ptr(), out.capacity()), (ptr, cap), "{len} of {N}");
                    }
                    put_short(&mut out, &text, len);
                    assert_eq!(out, [b"<", &text[..len], &text[..len]].concat());
                }
            }
        }
        check::<8>();
        check::<18>();
        check::<32>();
    }

    #[test]
    fn a_date_and_time_has_each_field_in_its_place() {
        let fields = |year, month, day, hour, minute, second, ticks| DateTimeFields {
            year,
            month,
            day,
            hour,
            minute,
            second,
            ticks,
        };
        for (fields, text) in [
            (DateTimeFields::default(), "0000-00-00T00:00:00.0000000Z"),
            (
                fields(1601, 1, 2, 3, 4, 5, 6),
                "1601-01-02T03:04:05.0000006Z",
            ),
            (
                fields(2024, 10, 20, 10, 20, 30, 1_234_567),
                "2024-10-20T10:20:30.1234567Z",
            ),
            (
                fields(9999, 12, 31, 23, 59, 59, 9_999_999),
                "9999-12-31T23:59:59.9999999Z",
            ),
        ] {
            let mut out = Vec::new();
            ValueRenderer::new().write_datetime(&mut out, fields);
            assert_eq!(String::from_utf8(out).unwrap(), text);
        }
    }

    #[test]
    fn integers_and_hex_render_as_std_does() {
        let json = |value: BinXmlValue<'_>| {
            let mut out = Vec::new();
            ValueRenderer::new()
                .write_json_value_text(&mut out, &value)
                .unwrap();
            String::from_utf8(out).unwrap()
        };
        macro_rules! check {
            ($($variant:ident: $ty:ty),*) => {$(
                let edges = [0i64, 9, 10, 99, -1, -9, -10].map(|v| v as $ty);
                for v in edges.into_iter().chain([<$ty>::MIN, <$ty>::MAX]) {
                    assert_eq!(json(BinXmlValue::$variant(v)), v.to_string());
                }
            )*};
        }
        check!(Int8Type: i8, UInt8Type: u8, Int16Type: i16, UInt16Type: u16, Int32Type: i32,
            UInt32Type: u32, Int64Type: i64, UInt64Type: u64);
        for v in [0, 9, 10, 15, 16, 0xdead_beef, u64::MAX] {
            assert_eq!(json(BinXmlValue::HexInt64Type(v)), format!("{v:#x}"));
        }
        assert_eq!(json(BinXmlValue::HexInt32Type(u32::MAX)), "0xffffffff");
    }
}
