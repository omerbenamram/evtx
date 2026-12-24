//! UTF-16LE utilities used by BinXML parsing and IR rendering.
//!
//! The EVTX BinXML stream stores most text as UTF-16LE. Decoding those strings
//! eagerly into UTF-8 creates allocator churn and extra copies. This module
//! keeps UTF-16LE slices borrowed from the underlying chunk and provides:
//! - validation and trimming helpers for UTF-16LE payloads,
//! - on-demand UTF-8 decoding for legacy paths.

use bumpalo::Bump;
use bumpalo::collections::String as BumpString;

/// Errors that can occur while validating or decoding UTF-16LE data.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum Utf16LeDecodeError {
    /// The input byte slice has an odd length.
    OddLength,
    /// The UTF-16LE data contains invalid surrogate pairs.
    InvalidData,
}

/// A borrowed UTF-16LE slice plus a logical code-unit length.
///
/// `num_chars` counts UTF-16 code units (not Unicode scalar values) and
/// limits how much of `bytes` should be considered during rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Utf16LeSlice<'a> {
    bytes: &'a [u8],
    num_chars: usize,
}

impl<'a> Utf16LeSlice<'a> {
    /// Create a new UTF-16LE slice view.
    pub fn new(bytes: &'a [u8], num_chars: usize) -> Self {
        Utf16LeSlice { bytes, num_chars }
    }

    /// Borrow the code units preceding the first UTF-16 NUL, if present.
    pub(crate) fn until_nul(bytes: &'a [u8]) -> Self {
        // Subtracting one from a zero unit sets its high bit. Mask out high
        // bits that were already set. A borrow can also mark a later unit,
        // so only the lowest marked unit is guaranteed to be a NUL.
        let (groups, tail) = bytes.as_chunks::<8>();
        for (i, group) in groups.iter().enumerate() {
            let word = u64::from_le_bytes(*group);
            let zeros = word.wrapping_sub(0x0001_0001_0001_0001) & !word & 0x8000_8000_8000_8000;
            if zeros != 0 {
                return Self::new(bytes, i * 4 + zeros.trailing_zeros() as usize / 16);
            }
        }
        // An odd final byte is not a code unit.
        let units = tail.as_chunks::<2>().0;
        let count = units.iter().position(|u| *u == [0, 0]);
        Self::new(bytes, groups.len() * 4 + count.unwrap_or(units.len()))
    }

    /// Create an empty UTF-16LE slice.
    pub(crate) fn empty() -> Self {
        Utf16LeSlice {
            bytes: &[],
            num_chars: 0,
        }
    }

    /// Returns the UTF-16LE byte slice truncated to `num_chars`.
    pub fn as_bytes(&self) -> &'a [u8] {
        let max = self.num_chars.saturating_mul(2).min(self.bytes.len());
        &self.bytes[..max]
    }

    /// Returns the number of UTF-16 code units in this slice.
    pub fn num_chars(&self) -> usize {
        self.num_chars
    }

    /// Returns true if the slice contains no UTF-16 code units.
    pub fn is_empty(&self) -> bool {
        self.num_chars == 0 || self.bytes.is_empty()
    }

    /// Decode the UTF-16LE slice into a UTF-8 string.
    pub fn to_string(&self) -> Result<String, Utf16LeDecodeError> {
        let (units, tail) = self.as_bytes().as_chunks::<2>();
        if tail.is_empty()
            && let Some(text) = ascii_string(units)
        {
            return Ok(text);
        }
        let mut out = String::with_capacity(self.as_bytes().len() / 2);
        self.push_to(&mut out)?;
        Ok(out)
    }

    /// Decode the UTF-16LE slice onto the end of `out`, which an error leaves as it was.
    pub(crate) fn push_to(&self, out: &mut String) -> Result<(), Utf16LeDecodeError> {
        // Most names are ASCII. A NUL is kept, as the decoder below keeps it.
        let (units, tail) = self.as_bytes().as_chunks::<2>();
        if tail.is_empty()
            && let Some(text) = ascii_units(units)
        {
            // The mask changes nothing: each unit is below 0x80. It shows the compiler that
            // each char is one byte of UTF-8, so that it leaves out the longer encodings.
            out.extend(text.map(|low| char::from(low & 0x7F)));
            return Ok(());
        }
        let start = out.len();
        decode_utf16le(self.as_bytes(), false, |ch| out.push(ch))
            .inspect_err(|_| out.truncate(start))
    }
}

/// The low bytes of `units` when every one is ASCII, each then a character. NULs are kept:
/// each caller decides whether a NUL ends its string.
#[inline]
fn ascii_units(units: &[[u8; 2]]) -> Option<impl Iterator<Item = u8>> {
    let bits = units
        .iter()
        .fold(0u16, |acc, unit| acc | u16::from_le_bytes(*unit));
    (bits < 0x80).then(|| units.iter().map(|&[low, _]| low))
}

/// [`ascii_units`] as a string of its own. The check cannot fail on ASCII: collecting the bytes
/// and checking them once is faster than pushing a char for each.
#[inline]
fn ascii_string(units: &[[u8; 2]]) -> Option<String> {
    String::from_utf8(ascii_units(units)?.collect()).ok()
}

/// The one UTF-16LE decoder: push each char of `bytes` (stopping at the first
/// NUL when `until_nul`). Odd length is `OddLength`, unpaired surrogates are
/// `InvalidData`.
fn decode_utf16le(
    bytes: &[u8],
    until_nul: bool,
    mut push: impl FnMut(char),
) -> Result<(), Utf16LeDecodeError> {
    if !bytes.len().is_multiple_of(2) {
        return Err(Utf16LeDecodeError::OddLength);
    }
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|u| u16::from_le_bytes(*u));
    for ch in char::decode_utf16(units) {
        match ch.map_err(|_| Utf16LeDecodeError::InvalidData)? {
            '\0' if until_nul => break,
            ch => push(ch),
        }
    }
    Ok(())
}

/// Decode up to `num_chars` UTF-16LE code units (stopping at NUL) into a
/// bump-allocated UTF-8 string slice.
pub(crate) fn decode_utf16le_bytes_to_bump_str<'a>(
    bytes: &[u8],
    num_chars: usize,
    bump: &'a Bump,
) -> Result<&'a str, Utf16LeDecodeError> {
    if bytes.is_empty() || num_chars == 0 {
        return Ok("");
    }
    if !bytes.len().is_multiple_of(2) {
        return Err(Utf16LeDecodeError::OddLength);
    }
    let limit = num_chars.min(bytes.len() / 2);
    let mut out = BumpString::with_capacity_in(limit, bump);
    decode_utf16le(&bytes[..limit * 2], true, |ch| out.push(ch))?;
    Ok(out.into_bump_str())
}

/// Decode a UTF-16LE byte slice until the first NUL (0x0000), if present.
pub(crate) fn decode_utf16le_bytes_z(bytes: &[u8]) -> Result<String, Utf16LeDecodeError> {
    let mut out = String::with_capacity(bytes.len() / 2);
    decode_utf16le(bytes, true, |ch| out.push(ch))?;
    Ok(out)
}

/// Decode a UTF-16LE byte slice up to the first NUL (`0x0000`), ignoring any trailing odd byte
/// and replacing unpaired surrogates with `U+FFFD`.
pub(crate) fn decode_utf16le_lossy_z(bytes: &[u8]) -> String {
    let units = bytes.as_chunks::<2>().0;
    // Strings usually end with their NUL; strip it before the single-pass ASCII check so
    // ordinary ASCII strings avoid scanning for NUL up front.
    let units = units.strip_suffix(&[[0, 0]]).unwrap_or(units);
    if units.is_empty() {
        return String::new();
    }
    if let Some(mut text) = ascii_string(units) {
        if let Some(nul) = text.find('\0') {
            text.truncate(nul);
        }
        return text;
    }
    let len = units
        .iter()
        .position(|unit| *unit == [0, 0])
        .unwrap_or(units.len());
    let units = &units[..len];
    let mut out = String::with_capacity(units.len());
    for ch in char::decode_utf16(units.iter().map(|unit| u16::from_le_bytes(*unit))) {
        out.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        Utf16LeDecodeError as E, Utf16LeSlice, decode_utf16le_bytes_to_bump_str,
        decode_utf16le_lossy_z,
    };

    #[test]
    fn lossy_z_decodes_ascii_surrogates_nul_and_odd_tail() {
        let le = |u: &[u16]| u.iter().flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>();
        // Empty and odd single byte.
        assert_eq!(decode_utf16le_lossy_z(&[]), "");
        assert_eq!(decode_utf16le_lossy_z(&[0x61]), "");
        // ASCII + surrogate pair (non-BMP) + lone surrogates -> U+FFFD + embedded NUL truncation.
        let mut bytes = le(&[0x61, 0xD83D, 0xDE00, 0xD800, 0xDC00, 0xD800, 0, 0x62]);
        assert_eq!(
            decode_utf16le_lossy_z(&bytes),
            "a\u{1F600}\u{10000}\u{FFFD}"
        );
        // Trailing odd byte after non-NUL content is ignored.
        let mut odd = le(&[0x61, 0xD800, 0x62]);
        odd.push(0x99);
        assert_eq!(decode_utf16le_lossy_z(&odd), "a\u{FFFD}b");
        // Lone low surrogate and lone high surrogate at end.
        bytes = le(&[0xDC00, 0x61, 0xD800]);
        assert_eq!(decode_utf16le_lossy_z(&bytes), "\u{FFFD}a\u{FFFD}");
        // Multi-chunk decode with a surrogate pair straddling the 1024-unit chunk boundary.
        let mut units = vec![0x0061u16; 1023];
        units.extend_from_slice(&[0xD83D, 0xDE00, 0x0062]);
        let mut expected = "a".repeat(1023);
        expected.push_str("\u{1F600}b");
        assert_eq!(decode_utf16le_lossy_z(&le(&units)), expected);
    }

    #[test]
    fn decode_rejects_unpaired_surrogates_and_stops_at_nul() {
        let bump = bumpalo::Bump::new();
        let le = |u: &[u16]| u.iter().flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>();
        let bump_str = |u: &[u16]| decode_utf16le_bytes_to_bump_str(&le(u), u.len(), &bump);
        let owned = |u: &[u16]| Utf16LeSlice::new(&le(u), u.len()).to_string();
        assert_eq!(
            bump_str(&[0x61, 0xD83D, 0xDE00, 0, 0xD800]),
            Ok("a\u{1F600}")
        );
        assert_eq!(owned(&[0x61, 0, 0x62]).as_deref(), Ok("a\0b"));
        for bad in [&[0xD800][..], &[0xDC00], &[0xD800, 0], &[0xD800, 0x61]] {
            assert_eq!(bump_str(bad), Err(E::InvalidData));
            assert_eq!(owned(bad), Err(E::InvalidData));
        }
        assert_eq!(
            decode_utf16le_bytes_to_bump_str(&[0x61, 0, 0x62], 1, &bump),
            Err(E::OddLength)
        );
    }

    #[test]
    fn to_string_decodes_ascii_and_keeps_strict_errors() {
        let le = |u: &[u16]| u.iter().flat_map(|u| u.to_le_bytes()).collect::<Vec<u8>>();
        let owned = |u: &[u16]| Utf16LeSlice::new(&le(u), u.len()).to_string();
        assert_eq!(owned(&[]).as_deref(), Ok(""));
        assert_eq!(owned(&[0x41, 0x7f, 0, 0x42]).as_deref(), Ok("A\u{7f}\0B"));
        // A high byte that is not zero under an ASCII low byte is another character.
        assert_eq!(owned(&[0x41, 0x0141]).as_deref(), Ok("A\u{141}"));
        assert_eq!(owned(&[0x80]).as_deref(), Ok("\u{80}"));
        assert_eq!(owned(&[0xFEFF, 0x41]).as_deref(), Ok("\u{FEFF}A"));
        assert_eq!(owned(&[0x41, 0xDC00]), Err(E::InvalidData));
        // Only `num_chars` code units are decoded.
        assert_eq!(
            Utf16LeSlice::new(&le(&[0x41, 0x42, 0x43]), 2)
                .to_string()
                .as_deref(),
            Ok("AB")
        );
        // An odd number of bytes is an error, ASCII or not.
        assert_eq!(
            Utf16LeSlice::new(&[0x41, 0, 0x42], 2).to_string(),
            Err(E::OddLength)
        );
        assert_eq!(Utf16LeSlice::new(&[0x41], 1).to_string(), Err(E::OddLength));

        // Onto what is there, which an error part way through leaves as it was.
        let mut out = "x".to_string();
        let text = le(&[0x141, 0x41]);
        assert_eq!(Utf16LeSlice::new(&text, 2).push_to(&mut out), Ok(()));
        let text = le(&[0x141, 0xDC00]);
        assert!(Utf16LeSlice::new(&text, 2).push_to(&mut out).is_err());
        assert_eq!(out, "x\u{141}A");
    }

    #[test]
    fn nul_search_preserves_code_units_on_unaligned_input() {
        for fill in [1u16, 0x100, 0x7fff, 0x8000, 0xd800, 0xffff] {
            for len in 0..=33 {
                for nul in 0..=len {
                    let mut bytes = vec![0xaa]; // unaligned slice start
                    for i in 0..len {
                        bytes.extend_from_slice(&if i == nul { 0 } else { fill }.to_le_bytes());
                    }
                    let bytes = &bytes[1..];
                    let actual = Utf16LeSlice::until_nul(bytes);
                    assert_eq!(
                        actual.num_chars(),
                        nul,
                        "fill {fill:#x}, len {len}, NUL {nul}"
                    );
                    assert_eq!(actual.as_bytes(), &bytes[..nul * 2]);
                }
            }
        }
    }

    #[test]
    fn nul_search_matches_a_scan_of_each_code_unit() {
        // Mix zero bytes, high bits, surrogates and 1 just after a NUL,
        // which can receive a borrow from the preceding unit.
        const UNITS: [u16; 8] = [0, 1, 0x100, 0x41, 0x7fff, 0x8000, 0xd83d, 0xdc00];
        for mut index in 0..UNITS.len().pow(4) {
            // A nonzero group before the mixed one exercises the group
            // offset. A NUL follows in the tail if neither group has one.
            let mut bytes = [0; 19];
            bytes[..8].fill(1);
            for pair in bytes[8..16].chunks_exact_mut(2) {
                pair.copy_from_slice(&UNITS[index % UNITS.len()].to_le_bytes());
                index /= UNITS.len();
            }
            // Include every tail length and an odd last byte.
            for end in 0..=bytes.len() {
                let input = &bytes[..end];
                let nul = input.chunks_exact(2).position(|u| u == [0, 0]);
                assert_eq!(
                    Utf16LeSlice::until_nul(input).num_chars(),
                    nul.unwrap_or(end / 2),
                    "{input:?}"
                );
            }
        }
    }
}

/// The UTF-16 code units of little-endian `bytes`; an odd last byte is left out.
pub(crate) fn utf16le_units(bytes: &[u8]) -> impl Iterator<Item = u16> + '_ {
    bytes
        .chunks_exact(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
}
