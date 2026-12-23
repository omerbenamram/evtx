//! Writing text: escaped UTF-16 and Windows-1252, numbers and times.

use crate::bytes::{u16_at, u64_at};
use crate::out::Out;

/// What a piece of text is written into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// A JSON string.
    Json,
    /// XML text.
    Text,
    /// A quoted XML attribute.
    Attribute,
    /// Text that is not escaped, such as a CDATA section's.
    Raw,
}

const REPLACEMENT: u32 = 0xfffd;
const UPPER: &[u8; 16] = b"0123456789ABCDEF";
const LOWER: &[u8; 16] = b"0123456789abcdef";

/// The most bytes that one UTF-16 unit can turn into.
const WORST: usize = 6;

/// The top bit of each of a word's eight bytes, and the lowest.
const HIGH: u64 = 0x8080_8080_8080_8080;
const LOW: u64 = 0x0101_0101_0101_0101;

/// The bits of each of four units that no ASCII character has.
const NOT_ASCII: u64 = 0xff80_ff80_ff80_ff80;

/// Three tests for the ASCII characters that a mode escapes: `(byte | mask) == value`.
struct Escapes {
    mask: [u64; 3],
    value: [u64; 3],
}

impl Escapes {
    fn of(mode: Mode) -> Escapes {
        let lanes = |mask: [u64; 3], value: [u8; 3]| Escapes {
            mask: [mask[0] * LOW, mask[1] * LOW, mask[2] * LOW],
            value: [
                value[0] as u64 * LOW,
                value[1] as u64 * LOW,
                value[2] as u64 * LOW,
            ],
        };
        match mode {
            Mode::Json => lanes([0, 0, 0], [b'"', b'\\', b'\\']),
            // `<` and `>` differ in one bit, as do `&` and `'`.
            Mode::Text => lanes([0, 2, 0], [b'&', b'>', b'&']),
            Mode::Attribute => lanes([1, 2, 0], [b'\'', b'>', b'"']),
            Mode::Raw => lanes([0, 0, 0], [0, 0, 0]),
        }
    }

    /// The top bit of each byte of `word`, which are ASCII, that can't be copied as it is.
    #[inline(always)]
    fn special(&self, word: u64) -> u64 {
        // With its top bit set, no byte borrows from the next.
        let mut plain = (word | HIGH).wrapping_sub(0x20 * LOW);
        plain &= (((word | self.mask[0]) ^ self.value[0]) | HIGH).wrapping_sub(LOW);
        plain &= (((word | self.mask[1]) ^ self.value[1]) | HIGH).wrapping_sub(LOW);
        plain &= (((word | self.mask[2]) ^ self.value[2]) | HIGH).wrapping_sub(LOW);
        !plain & HIGH
    }
}

/// The low byte of each of the eight units in two words. After one that isn't ASCII, they are
/// something else.
#[inline(always)]
fn pack(first: u64, second: u64) -> u64 {
    let half = |word: u64| {
        let pairs = (word | word >> 8) & 0x0000_ffff_0000_ffff;
        (pairs | pairs >> 16) & 0xffff_ffff
    };
    half(first) | half(second) << 32
}

/// The top bit of the byte that `pack` gives for each unit that isn't ASCII.
#[inline(never)]
fn not_ascii(first: u64, second: u64) -> u64 {
    let half = |word: u64| {
        let above = word & NOT_ASCII;
        let any = (above & 0x7fff_7fff_7fff_7fff).wrapping_add(0x7fff_7fff_7fff_7fff) | above;
        any >> 8 & 0x0080_0080_0080_0080
    };
    pack(half(first), half(second))
}

/// Writes the UTF-16 text in the `len` bytes of `data` at `start`, up to its first NUL.
#[inline(always)]
pub fn utf16(out: &mut Out, data: &[u8], start: usize, len: usize, mode: Mode) {
    let escapes = Escapes::of(mode);
    let mut at = start;
    let last = start + len / 2 * 2;
    let dst = out.room(len / 2 * WORST + 8);
    let mut end = 0;
    while at < last {
        // This reads what is after the text too, and writes it past `end`.
        if let (Some(first), Some(second)) = (u64_at(data, at), u64_at(data, at + 8))
            && let Some(to) = dst.get_mut(end..)
            && let Some(to) = to.first_chunk_mut::<8>()
        {
            let word = pack(first, second);
            *to = word.to_le_bytes();
            let mut special = escapes.special(word);
            if (first | second) & NOT_ASCII != 0 {
                special |= not_ascii(first, second);
            }
            let plain = if special == 0 {
                8
            } else {
                special.trailing_zeros() as usize / 8
            };
            let left = (last - at) / 2;
            if plain >= left {
                end += left;
                break;
            }
            at += plain * 2;
            end += plain;
            if plain == 8 {
                continue;
            }
        }
        let unit = u16_at(data, at).unwrap_or(0);
        if unit == 0 {
            break;
        }
        let next = if at + 2 < last {
            u16_at(data, at + 2)
        } else {
            None
        };
        let (code, units) = decode(unit, next);
        end = character(dst, end, code, mode, UPPER);
        at += units * 2;
    }
    out.advance(end);
}

/// Stands for a lone surrogate, which XML writes as `_`.
const LONE: u32 = u32::MAX;

/// The character that starts with `unit`, and how many units it takes.
#[inline(always)]
fn decode(unit: u16, next: Option<u16>) -> (u32, usize) {
    if unit < 0xd800 || unit > 0xdfff {
        return (unit as u32, 1);
    }
    if unit < 0xdc00
        && let Some(low) = next
        && low >= 0xdc00
        && low <= 0xdfff
    {
        let high = unit as u32 - 0xd800;
        return (0x10000 + (high << 10) + (low as u32 - 0xdc00), 2);
    }
    (LONE, 1)
}

/// Writes one character at `dst[end..]`, which has room for it, and gives where it ends.
#[inline(always)]
fn character(dst: &mut [u8], end: usize, code: u32, mode: Mode, hex: &[u8; 16]) -> usize {
    if code < 0x80 {
        let byte = code as u8;
        let escaped: &[u8] = match (mode, byte) {
            (Mode::Raw, 0) => b"\0",
            (Mode::Json, b'"') => b"\\\"",
            (Mode::Json, b'\\') => b"\\\\",
            (Mode::Json, b'\n') => b"\\n",
            (Mode::Json, b'\r') => b"\\r",
            (Mode::Json, b'\t') => b"\\t",
            (Mode::Json, 0x08) => b"\\b",
            (Mode::Json, 0x0c) => b"\\f",
            (Mode::Json, 0..=0x1f) => {
                let digits = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    hex[(byte >> 4) as usize],
                    hex[(byte & 15) as usize],
                ];
                dst[end..end + 6].copy_from_slice(&digits);
                return end + 6;
            }
            (Mode::Json | Mode::Raw, _) | (_, b'\t' | b'\n' | b'\r') => {
                dst[end] = byte;
                return end + 1;
            }
            (_, b'&') => b"&amp;",
            (_, b'<') => b"&lt;",
            (_, b'>') => b"&gt;",
            (Mode::Attribute, b'"') => b"&quot;",
            (Mode::Attribute, b'\'') => b"&apos;",
            (_, 0..=0x1f) => b"_",
            _ => {
                dst[end] = byte;
                return end + 1;
            }
        };
        let to = end + escaped.len();
        dst[end..to].copy_from_slice(escaped);
        return to;
    }
    let mut code = code;
    if code == LONE || code == 0xfffe || code == 0xffff {
        if mode == Mode::Text || mode == Mode::Attribute {
            dst[end] = b'_';
            return end + 1;
        }
        if code == LONE {
            code = REPLACEMENT;
        }
    }
    let low = |shift: u32| 0x80 | (code >> shift & 0x3f) as u8;
    if code < 0x800 {
        dst[end] = 0xc0 | (code >> 6) as u8;
        dst[end + 1] = low(0);
        end + 2
    } else if code < 0x10000 {
        dst[end] = 0xe0 | (code >> 12) as u8;
        dst[end + 1] = low(6);
        dst[end + 2] = low(0);
        end + 3
    } else {
        dst[end] = 0xf0 | (code >> 18) as u8;
        dst[end + 1] = low(12);
        dst[end + 2] = low(6);
        dst[end + 3] = low(0);
        end + 4
    }
}

/// Writes one character that isn't in a UTF-16 string.
pub fn one_character(out: &mut Out, code: u32, mode: Mode) {
    let end = character(out.room(8), 0, code, mode, LOWER);
    out.advance(end);
}

/// The characters of the bytes 0x80 to 0x9f in Windows-1252, as the Encoding Standard has them.
const WINDOWS_1252: [u16; 32] = [
    0x20ac, 0x81, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x8d, 0x017d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    0x02dc, 0x2122, 0x0161, 0x203a, 0x0153, 0x9d, 0x017e, 0x0178,
];

/// Writes the Windows-1252 text in `raw`, without its NULs.
pub fn ansi(out: &mut Out, raw: &[u8], mode: Mode) {
    for &byte in raw {
        let code = match byte {
            0 => continue,
            0x80..=0x9f => WINDOWS_1252[(byte - 0x80) as usize] as u32,
            _ => byte as u32,
        };
        one_character(out, code, mode);
    }
}

/// Changes what was written from `start` on, so that it holds no character that XML forbids.
/// Those are the C0 controls but tab, LF and CR, and U+FFFE and U+FFFF, which become `_`.
pub fn allow_in_xml(out: &mut Out, start: usize) {
    let forbidden = |text: &[u8], at: usize| match text[at] {
        b'\t' | b'\n' | b'\r' => 0,
        0..=0x1f => 1,
        0xef if at + 2 < text.len() && text[at + 1] == 0xbf && text[at + 2] >= 0xbe => 3,
        _ => 0,
    };
    let written = out.split_off(start);
    let mut at = 0;
    while at < written.len() {
        let len = forbidden(&written, at);
        if len == 0 {
            out.push(written[at]);
            at += 1;
        } else {
            out.push(b'_');
            at += len;
        }
    }
}

/// Writes `value` in decimal.
#[inline(always)]
pub fn decimal(out: &mut Out, value: u64) {
    if value < 10 {
        out.push(b'0' + value as u8);
    } else {
        long_decimal(out, value);
    }
}

const EIGHT_DIGITS: u64 = 100_000_000;

/// Writes `value`, which isn't 0.
#[inline(never)]
fn long_decimal(out: &mut Out, value: u64) {
    if value >= EIGHT_DIGITS {
        long_decimal(out, value / EIGHT_DIGITS);
        out.put_word(eight_digits(value % EIGHT_DIGITS) | ZEROS, 8);
        return;
    }
    let digits = eight_digits(value);
    let zeros = digits.trailing_zeros() / 8;
    out.put_word((digits | ZEROS) >> (zeros * 8), 8 - zeros as usize);
}

/// Eight times the digit `0`.
const ZEROS: u64 = 0x3030_3030_3030_3030;

/// The eight digits of a value that has no more, one in each byte, with the first in the lowest.
#[inline(always)]
fn eight_digits(value: u64) -> u64 {
    // Two numbers of four digits, then four of two, then eight digits. Each step divides all the
    // lanes at once, by multiplying with a rounded inverse that is exact for numbers this small.
    let high = value / 10_000;
    let fours = high | (value - high * 10_000) << 32;
    let hundreds = (fours * 10_486) >> 20 & 0x0000_007f_0000_007f;
    let twos = hundreds | (fours - hundreds * 100) << 16;
    let tens = (twos * 103) >> 10 & 0x000f_000f_000f_000f;
    tens | (twos - tens * 10) << 8
}

pub fn signed(out: &mut Out, value: i64) {
    if value < 0 {
        out.push(b'-');
    }
    decimal(out, value.unsigned_abs());
}

/// Writes `value` as `0x` and its lowercase hexadecimal digits.
pub fn hexadecimal(out: &mut Out, value: u64) {
    let digits = (16 - value.leading_zeros() as usize / 4).max(1);
    out.put(b"0x");
    for digit in (0..digits).rev() {
        out.push(LOWER[(value >> (digit * 4) & 15) as usize]);
    }
}

/// Writes each byte as two uppercase hexadecimal digits.
pub fn binary(out: &mut Out, bytes: &[u8]) {
    let dst = out.room(bytes.len() * 2);
    let mut at = 0;
    for &byte in bytes {
        dst[at] = UPPER[(byte >> 4) as usize];
        dst[at + 1] = UPPER[(byte & 15) as usize];
        at += 2;
    }
    out.advance(at);
}

/// Writes a GUID in braces and lowercase.
pub fn guid(out: &mut Out, bytes: &[u8; 16]) {
    const ORDER: [u8; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    let mut text = [b'-'; 38];
    text[0] = b'{';
    text[37] = b'}';
    let mut at = 1;
    for i in 0..16 {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            at += 1;
        }
        let byte = bytes[ORDER[i] as usize];
        text[at] = LOWER[(byte >> 4) as usize];
        text[at + 1] = LOWER[(byte & 15) as usize];
        at += 2;
    }
    out.put(&text);
}

/// A date and a time of day, to 100 nanoseconds.
#[derive(Clone, Copy, Default)]
pub struct Time {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    pub ticks: u32,
}

const TICKS_PER_SECOND: u64 = 10_000_000;
const TICKS_PER_DAY: u64 = 86_400 * TICKS_PER_SECOND;

impl Time {
    /// A FILETIME's time. One past `i64::MAX` has none, and Windows writes zeros for it.
    pub fn of_filetime(filetime: u64) -> Time {
        if filetime > i64::MAX as u64 {
            return Time::default();
        }
        let days = filetime / TICKS_PER_DAY;
        let ticks = filetime % TICKS_PER_DAY;
        // Counts days from 0000-03-01, 584,694 days before 1601-01-01, in eras of 400 years.
        let z = days + 584_694;
        let era = z / 146_097;
        let doe = (z % 146_097) as u32;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = era * 400 + yoe as u64 + (month <= 2) as u64;
        let seconds = (ticks / TICKS_PER_SECOND) as u32;
        Time {
            year: (year % 10_000) as u32,
            month,
            day: doy - (153 * mp + 2) / 5 + 1,
            hour: seconds / 3_600,
            minute: seconds / 60 % 60,
            second: seconds % 60,
            ticks: (ticks % TICKS_PER_SECOND) as u32,
        }
    }

    /// A SYSTEMTIME's time. One that is no valid time is 1601-01-01, as Windows has it.
    pub fn of_systemtime(bytes: &[u8; 16]) -> Time {
        let field = |i: usize| u16::from_le_bytes([bytes[2 * i], bytes[2 * i + 1]]) as u32;
        let (year, month, day) = (field(0), field(1), field(3));
        let (hour, minute, second, milliseconds) = (field(4), field(5), field(6), field(7));
        let valid = year >= 1601
            && year <= 30827
            && month >= 1
            && month <= 12
            && day >= 1
            && day <= days_in_month(year, month)
            && hour < 24
            && minute < 60
            && second < 60
            && milliseconds < 1_000;
        if !valid {
            return Time {
                year: 1601,
                month: 1,
                day: 1,
                ..Time::default()
            };
        }
        Time {
            year: year % 10_000,
            month,
            day,
            hour,
            minute,
            second,
            ticks: milliseconds * 10_000,
        }
    }

    pub fn write(self, out: &mut Out) {
        let mut text = *b"0000-00-00T00:00:00.0000000Z";
        digits(&mut text, 0, 4, self.year);
        digits(&mut text, 5, 2, self.month);
        digits(&mut text, 8, 2, self.day);
        digits(&mut text, 11, 2, self.hour);
        digits(&mut text, 14, 2, self.minute);
        digits(&mut text, 17, 2, self.second);
        digits(&mut text, 20, 7, self.ticks);
        out.put(&text);
    }
}

fn days_in_month(year: u32, month: u32) -> u32 {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

#[inline(always)]
fn digits(text: &mut [u8; 28], at: usize, count: usize, mut value: u32) {
    for i in (at..at + count).rev() {
        text[i] = b'0' + (value % 10) as u8;
        value /= 10;
    }
}

/// Writes a finite float's shortest decimal form, which `shortest` holds as `Display` writes
/// it, in the layout of the Rust parser: with an exponent when the first digit's power of ten
/// is outside `least..=most`, and with a `.0` when it is a whole number.
fn float(out: &mut Out, shortest: &str, least: i32, most: i32) {
    let mut significant: Vec<u8> = Vec::new();
    // The power of ten of the first digit that isn't zero.
    let mut exponent = 0;
    let mut whole = 0;
    let mut seen_point = false;
    let mut leading = 0;
    for &byte in shortest.as_bytes() {
        match byte {
            b'-' => out.push(b'-'),
            b'.' => seen_point = true,
            b'0' if significant.is_empty() => {
                if seen_point {
                    leading += 1;
                }
            }
            _ => {
                if significant.is_empty() && seen_point {
                    exponent = -1 - leading;
                }
                significant.push(byte);
                if !seen_point {
                    whole += 1;
                }
            }
        }
    }
    if significant.is_empty() {
        out.put(b"0.0");
        return;
    }
    if whole > 0 {
        exponent = whole - 1;
    }
    while significant.len() > 1 && significant.last() == Some(&b'0') {
        significant.pop();
    }
    let count = significant.len() as i32;
    if exponent < least || exponent > most {
        out.push(significant[0]);
        if count > 1 {
            out.push(b'.');
            out.put(&significant[1..]);
        }
        out.push(b'e');
        out.push(if exponent < 0 { b'-' } else { b'+' });
        decimal(out, exponent.unsigned_abs() as u64);
    } else if exponent < 0 {
        out.put(b"0.");
        for _ in exponent..-1 {
            out.push(b'0');
        }
        out.put(&significant);
    } else if count - 1 <= exponent {
        out.put(&significant);
        for _ in count - 1..exponent {
            out.push(b'0');
        }
        out.put(b".0");
    } else {
        let point = exponent as usize + 1;
        out.put(&significant[..point]);
        out.push(b'.');
        out.put(&significant[point..]);
    }
}

pub fn float32(out: &mut Out, value: f32) {
    if value.is_nan() {
        out.put(b"NaN");
    } else if value.is_infinite() {
        out.put(if value < 0.0 { b"-inf" } else { b"inf" });
    } else {
        float(out, &format!("{value}"), -6, 12);
    }
}

pub fn float64(out: &mut Out, value: f64) {
    if value.is_nan() {
        out.put(b"NaN");
    } else if value.is_infinite() {
        out.put(if value < 0.0 { b"-inf" } else { b"inf" });
    } else {
        float(out, &format!("{value}"), -5, 15);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(value: u64) -> String {
        let mut out = Out::with_capacity(0);
        decimal(&mut out, value);
        String::from_utf8(out.into_vec()).unwrap()
    }

    #[test]
    fn decimals_are_as_display_writes_them() {
        // Each half of eight digits is computed alone, so these are all the cases.
        for half in 0..10_000 {
            for value in [half, half * 10_000, half * 10_001] {
                assert_eq!(written(value), value.to_string());
            }
        }
        let mut value = 1u64;
        for _ in 0..64 {
            for near in [value - 1, value, value.wrapping_add(1)] {
                assert_eq!(written(near), near.to_string());
            }
            value = value.wrapping_mul(10) | 1;
        }
        assert_eq!(written(u64::MAX), u64::MAX.to_string());
    }

    #[test]
    fn units_that_are_not_ascii_are_found() {
        for unit in 0x80..=u16::MAX as u64 {
            for lane in 0..8 {
                let mut words = [0x0041_0041_0041_0041; 2];
                let shift = lane % 4 * 16;
                words[lane / 4] = words[lane / 4] & !(0xffff << shift) | unit << shift;
                assert_eq!(not_ascii(words[0], words[1]), 0x80 << (lane * 8));
                let before = pack(words[0], words[1]) ^ 0x4141_4141_4141_4141;
                assert!(before == 0 || before.trailing_zeros() as usize / 8 >= lane);
            }
        }
    }

    #[test]
    fn plain_bytes_are_those_that_no_mode_escapes() {
        for byte in 0..0x80 {
            for (mode, escaped) in [
                (Mode::Json, "\"\\"),
                (Mode::Text, "&<>"),
                (Mode::Attribute, "&<>\"'"),
                (Mode::Raw, ""),
            ] {
                let is_plain = byte >= 0x20 && !escaped.contains(byte as u8 as char);
                for lane in 0..8 {
                    let word = 0x4141_4141_4141_4141 & !(0xff << (lane * 8)) | byte << (lane * 8);
                    let expected = if is_plain { 0 } else { 0x80 << (lane * 8) };
                    assert_eq!(
                        Escapes::of(mode).special(word),
                        expected,
                        "{byte:#x} {mode:?}"
                    );
                }
            }
        }
    }
}
