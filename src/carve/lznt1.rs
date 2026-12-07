//! LZNT1, the compression of NTFS compressed files, and the layout of its compression units on
//! disk.
//!
//! NTFS compresses a file in compression units of 16 clusters. A unit that compresses to at
//! least one cluster less is stored as a run of LZNT1 sub-blocks, each of which decodes to
//! 4 KiB, followed by unused space up to the next cluster. A unit that does not compress is
//! stored as it is, in 16 clusters, and a unit of zeros is not stored at all.
//!
//! A sub-block starts with a 2-byte little-endian header: the low 12 bits are its length less
//! 3 (with the header, so the length of what follows less 1), bits 12 to 14 are always `0b011`,
//! and bit 15 says whether it is compressed. A sub-block that is not compressed holds its 4 KiB
//! as they are. A header of zero ends the unit, and the rest of it decodes to zeros.
//!
//! In a compressed sub-block, a flag byte comes before each group of 8 tokens. A clear bit is a
//! literal byte; a set bit is a 2-byte back-reference into the sub-block's own output, whose
//! split between offset and length depends on how much of the sub-block has been decoded: the
//! offset has 4 bits up to 16 bytes, and one more each time that doubles, up to 12.
//!
//! This follows the decoder of ntfs-3g (`ntfs_decompress`): a compressed sub-block that decodes
//! to less than 4 KiB is filled with zeros to 4 KiB, and one stored as it is must hold 4 KiB.
//! Unlike it, a sub-block whose tokens are damaged keeps what it decoded to before the damage,
//! and the sub-blocks after it are still decoded: each header says where the next one starts.

/// How much a sub-block decodes to.
pub(crate) const SUB_BLOCK_SIZE: usize = 4096;
/// How many clusters a compression unit has.
pub(crate) const CLUSTERS_PER_UNIT: usize = 16;
/// The header of a sub-block stored as it is: 4096 bytes, not compressed.
pub(crate) const STORED_HEADER: u16 = 0x3FFF;

/// Why a sub-block could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    /// The header is zero: the compression unit has no more sub-blocks.
    End,
    /// The header is not that of a sub-block.
    BadHeader,
    /// The input ends before the sub-block does.
    Truncated,
    /// A back-reference points before the start of the sub-block.
    BadBackReference,
    /// The sub-block decodes to more than 4 KiB.
    Overflow,
}

/// The header of a sub-block, if `header` is one: whether it is compressed, and how many bytes
/// follow it.
pub(crate) fn parse_header(header: u16) -> Option<(bool, usize)> {
    (header & 0x7000 == 0x3000).then_some((header & 0x8000 != 0, usize::from(header & 0x0FFF) + 1))
}

/// Decodes the sub-block at the start of `input` into `out`, filling it to 4 KiB with zeros.
/// Gives how many bytes of `input` it takes, with its header, and what was wrong with its
/// tokens, if anything: then `out` holds what they decoded to before that. Its header says
/// where the next sub-block starts, so a damaged sub-block does not hide the ones after it.
///
/// The work is bounded by the sub-block's length, at most 4098 bytes, and its output, 4 KiB.
pub(crate) fn decode_sub_block(
    input: &[u8],
    out: &mut [u8; SUB_BLOCK_SIZE],
) -> Result<(usize, Option<Error>), Error> {
    let header = match input {
        [low, high, ..] => u16::from_le_bytes([*low, *high]),
        _ => return Err(Error::Truncated),
    };
    if header == 0 {
        return Err(Error::End);
    }
    let (compressed, len) = parse_header(header).ok_or(Error::BadHeader)?;
    let payload = input.get(2..2 + len).ok_or(Error::Truncated)?;
    if !compressed {
        if len != SUB_BLOCK_SIZE {
            return Err(Error::BadHeader);
        }
        out.copy_from_slice(payload);
        return Ok((2 + len, None));
    }
    let (decoded, damage) = match decode_compressed(payload, out) {
        Ok(decoded) => (decoded, None),
        Err((damage, decoded)) => (decoded, Some(damage)),
    };
    out[decoded..].fill(0);
    Ok((2 + len, damage))
}

/// Decodes the tokens of a compressed sub-block into `out`. Gives how many bytes they decode to,
/// or what is wrong with them and how many bytes decoded before that.
fn decode_compressed(
    payload: &[u8],
    out: &mut [u8; SUB_BLOCK_SIZE],
) -> Result<usize, (Error, usize)> {
    let mut at = 0usize;
    let mut pos = 0usize;
    while at < payload.len() {
        let flags = payload[at];
        at += 1;
        // Eight literals, which most of the start of a sub-block is.
        if flags == 0 && at + 8 <= payload.len() && pos + 8 <= SUB_BLOCK_SIZE {
            out[pos..pos + 8].copy_from_slice(&payload[at..at + 8]);
            at += 8;
            pos += 8;
            continue;
        }
        for bit in 0..8 {
            if at >= payload.len() {
                break;
            }
            if flags >> bit & 1 == 0 {
                *out.get_mut(pos).ok_or((Error::Overflow, pos))? = payload[at];
                at += 1;
                pos += 1;
                continue;
            }
            let token = match payload.get(at..at + 2) {
                Some(&[low, high]) => u16::from_le_bytes([low, high]),
                _ => return Err((Error::Truncated, pos)),
            };
            at += 2;
            // The offset takes as many bits as the position before this token needs, at
            // least 4 and at most 12 (a position is below 4096).
            let offset_bits = (usize::BITS - pos.saturating_sub(1).leading_zeros()).clamp(4, 12);
            let length_bits = 16 - offset_bits;
            let length = usize::from(token & ((1 << length_bits) - 1)) + 3;
            let offset = usize::from(token >> length_bits) + 1;
            if offset > pos {
                return Err((Error::BadBackReference, pos));
            }
            if pos + length > SUB_BLOCK_SIZE {
                return Err((Error::Overflow, pos));
            }
            let from = pos - offset;
            if offset >= length && length <= 16 && pos + 16 <= SUB_BLOCK_SIZE {
                // Most are short: 16 bytes at once, of which those past `length` are written
                // over by what comes next, or with zeros at the end.
                let mut copied = [0u8; 16];
                copied.copy_from_slice(&out[from..from + 16]);
                out[pos..pos + 16].copy_from_slice(&copied);
            } else if offset >= length {
                out.copy_within(from..from + length, pos);
            } else if offset == 1 {
                let byte = out[from];
                out[pos..pos + length].fill(byte);
            } else {
                // The source overlaps what is written: byte by byte, it repeats.
                for i in pos..pos + length {
                    out[i] = out[i - offset];
                }
            }
            pos += length;
        }
    }
    Ok(pos)
}

/// Where the clusters of a volume are in the source: their size, and the offset of the first
/// one, modulo that size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Clusters {
    pub(crate) size: u32,
    pub(crate) phase: u32,
}

impl Clusters {
    /// The cluster sizes that NTFS compression allows, the most common first, each with each
    /// start at a 512-byte sector: 15 in all.
    pub(crate) fn all() -> impl Iterator<Item = Clusters> {
        [4096u32, 2048, 1024, 512].into_iter().flat_map(|size| {
            (0..size)
                .step_by(512)
                .map(move |phase| Clusters { size, phase })
        })
    }

    /// The size of a compression unit.
    pub(crate) fn unit_size(self) -> usize {
        self.size as usize * CLUSTERS_PER_UNIT
    }

    /// The first cluster boundary at or after `offset`.
    fn next_boundary(self, offset: u64) -> u64 {
        let size = u64::from(self.size);
        let into = (offset + size - u64::from(self.phase)) % size;
        if into == 0 {
            offset
        } else {
            offset + (size - into)
        }
    }
}

/// What [`decode_units`] decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Decoded {
    /// How much of `out` it filled.
    pub(crate) len: usize,
    /// How many bytes of the input that took.
    pub(crate) input_len: usize,
}

/// Decodes the data of a file that NTFS compressed, from the start of the sub-block at
/// `input[0]` (at offset `start` in the source), into `out`, until `out` is full or the input
/// ends. That sub-block is the one at `out_in_unit` bytes into its compression unit, a multiple
/// of 4 KiB.
///
/// It takes the compression units of the file to follow each other on disk, each from the
/// first cluster after the data of the one before it (and after the header of zero that ends
/// it, which ntfs-3g writes in a cluster of its own when the data fills the last one), as NTFS
/// writes a file that is not fragmented. A unit after the first whose sub-block headers do not
/// hold up, or that takes more than 15 clusters, is taken to be stored as it is. Decoding
/// stops where the first unit's headers do not hold up.
///
/// Each unit takes at most 15 sub-blocks or 16 clusters of input, so the work is bounded by the
/// size of `out`.
pub(crate) fn decode_units(
    input: &[u8],
    start: u64,
    clusters: Clusters,
    out_in_unit: usize,
    out: &mut [u8],
) -> Decoded {
    let unit_size = clusters.unit_size();
    let mut sub_block = [0u8; SUB_BLOCK_SIZE];
    let mut at = 0usize;
    let mut len = 0usize;
    let mut first = true;
    let mut in_unit = out_in_unit;
    while len < out.len() && at < input.len() {
        let unit_start = at;
        // How much of `out` this unit fills.
        let wanted = (unit_size - in_unit).min(out.len() - len);
        let compressed = decode_unit(
            &input[at..],
            wanted,
            first,
            clusters,
            &mut sub_block,
            &mut out[len..len + wanted],
        );
        match compressed {
            Ok(taken) => {
                at += taken;
                len += wanted;
                // The header of zero that ends the unit, if it has one. ntfs-3g writes one even
                // when the unit's data fills its last cluster, in a cluster of its own.
                if input.get(at..at + 2) == Some(&[0, 0]) {
                    at += 2;
                }
            }
            Err((decoded, taken)) if first => {
                len += decoded;
                at += taken;
                break;
            }
            // Stored as it is: 16 clusters.
            Err(_) => {
                let held = (input.len() - unit_start).min(wanted);
                out[len..len + held].copy_from_slice(&input[unit_start..unit_start + held]);
                len += held;
                at = unit_start + unit_size;
                if held < wanted {
                    break;
                }
            }
        }
        first = false;
        in_unit = 0;
        if len < out.len() {
            let next = clusters.next_boundary(start + at as u64);
            at = (next - start) as usize;
        }
    }
    Decoded {
        len,
        input_len: at.min(input.len()),
    }
}

/// Decodes the sub-blocks of one compression unit, from the start of `input`, into `out`,
/// which is the part of the unit wanted. Gives how many bytes of `input` they take, or how much
/// of `out` decoded before an error, and from how many bytes.
fn decode_unit(
    input: &[u8],
    wanted: usize,
    first: bool,
    clusters: Clusters,
    sub_block: &mut [u8; SUB_BLOCK_SIZE],
    out: &mut [u8],
) -> Result<usize, (usize, usize)> {
    // A compressed unit saves at least a cluster. The first unit started before the input.
    let limit = if first {
        input.len()
    } else {
        input
            .len()
            .min(clusters.unit_size() - clusters.size as usize)
    };
    let input = &input[..limit];
    let mut at = 0usize;
    let mut len = 0usize;
    while len < wanted {
        match decode_sub_block(&input[at..], sub_block) {
            // A damaged sub-block keeps what it decoded to.
            Ok((taken, _)) => {
                let n = SUB_BLOCK_SIZE.min(wanted - len);
                out[len..len + n].copy_from_slice(&sub_block[..n]);
                at += taken;
                len += n;
            }
            // The rest of the unit is zeros.
            Err(Error::End) if len > 0 || first => {
                out[len..].fill(0);
                return Ok(at);
            }
            Err(_) => return Err((len, at)),
        }
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(input: &[u8]) -> Result<(usize, Vec<u8>), Error> {
        let mut out = [0xAAu8; SUB_BLOCK_SIZE];
        match decode_sub_block(input, &mut out)? {
            (taken, None) => Ok((taken, out.to_vec())),
            (_, Some(damage)) => Err(damage),
        }
    }

    /// A compressed sub-block with `payload` after its header.
    fn compressed(payload: &[u8]) -> Vec<u8> {
        let header = 0xB000 | (payload.len() as u16 - 1);
        let mut block = header.to_le_bytes().to_vec();
        block.extend_from_slice(payload);
        block
    }

    #[test]
    fn literals_and_a_back_reference_decode() {
        // "abc", then a back-reference of offset 3 and length 6 (3 + 3): "abcabc".
        let token: u16 = (2 << 12) | 3;
        let mut payload = vec![0b1000, b'a', b'b', b'c'];
        payload.extend_from_slice(&token.to_le_bytes());
        let (taken, out) = decode(&compressed(&payload)).unwrap();
        assert_eq!(taken, 2 + payload.len());
        assert_eq!(&out[..9], b"abcabcabc");
        assert!(out[9..].iter().all(|&b| b == 0));
    }

    #[test]
    fn the_offset_takes_more_bits_as_the_output_grows() {
        // 17 literals, then a back-reference: past 16 bytes the offset has 5 bits.
        let mut payload = vec![0, b'0', b'1', b'2', b'3', b'4', b'5', b'6', b'7'];
        payload.extend_from_slice(&[0, b'8', b'9', b'a', b'b', b'c', b'd', b'e', b'f']);
        payload.extend_from_slice(&[0b10, b'g']);
        // Offset 17 (16 + 1), length 4 (1 + 3).
        let token: u16 = (16 << 11) | 1;
        payload.extend_from_slice(&token.to_le_bytes());
        let (_, out) = decode(&compressed(&payload)).unwrap();
        assert_eq!(&out[..21], b"0123456789abcdefg0123");
    }

    #[test]
    fn a_stored_sub_block_is_copied() {
        let mut block = STORED_HEADER.to_le_bytes().to_vec();
        block.extend((0..SUB_BLOCK_SIZE).map(|i| i as u8));
        let (taken, out) = decode(&block).unwrap();
        assert_eq!(taken, 2 + SUB_BLOCK_SIZE);
        assert_eq!(out, block[2..]);
    }

    #[test]
    fn damaged_sub_blocks_are_errors() {
        assert_eq!(decode(&[]), Err(Error::Truncated));
        assert_eq!(decode(&[0x00]), Err(Error::Truncated));
        assert_eq!(decode(&[0, 0, 1, 2]), Err(Error::End));
        // Bits 12 to 14 are not 0b011.
        assert_eq!(decode(&[0x05, 0xC0, 0, 1]), Err(Error::BadHeader));
        // A sub-block stored as it is that is not 4 KiB.
        let mut short = 0x3010u16.to_le_bytes().to_vec();
        short.extend_from_slice(&[7; 0x11]);
        assert_eq!(decode(&short), Err(Error::BadHeader));
        // Longer than the input.
        assert_eq!(decode(&compressed(&[0, 1, 2])[..4]), Err(Error::Truncated));
        // A back-reference first, and one past the start.
        assert_eq!(
            decode(&compressed(&[1, 0, 0])),
            Err(Error::BadBackReference)
        );
        let far: u16 = 4 << 12;
        let mut payload = vec![0b10, b'a'];
        payload.extend_from_slice(&far.to_le_bytes());
        assert_eq!(decode(&compressed(&payload)), Err(Error::BadBackReference));
        // A back-reference cut short.
        assert_eq!(decode(&compressed(&[0b10, b'a', 0])), Err(Error::Truncated));
    }

    #[test]
    fn output_past_4_kib_is_an_error() {
        // One literal, then a back-reference of offset 1: at position 1 the length has 12 bits.
        // Length 4096 (0xFFD + 3) goes past the end.
        let mut payload = vec![0b10, b'x'];
        payload.extend_from_slice(&0x0FFDu16.to_le_bytes());
        assert_eq!(decode(&compressed(&payload)), Err(Error::Overflow));
        // Length 4095 fills it, and a literal after that goes past it.
        let mut payload = vec![0b010, b'x'];
        payload.extend_from_slice(&0x0FFCu16.to_le_bytes());
        payload.push(b'y');
        assert_eq!(decode(&compressed(&payload)), Err(Error::Overflow));
        payload.pop();
        let (_, out) = decode(&compressed(&payload)).unwrap();
        assert!(out.iter().all(|&b| b == b'x'));
    }

    #[test]
    fn a_damaged_sub_block_keeps_what_it_decoded_and_the_next_one_decodes() {
        // "ab", then a back-reference before the start; then a whole sub-block.
        let mut input = compressed(&[0b100, b'a', b'b', 0xFF, 0xFF]);
        input.extend_from_slice(&compressed(&[0, b'c', b'd']));
        let mut out = [0xAAu8; SUB_BLOCK_SIZE];
        let (taken, damage) = decode_sub_block(&input, &mut out).unwrap();
        assert_eq!((taken, damage), (7, Some(Error::BadBackReference)));
        assert_eq!(&out[..3], b"ab\0");
        assert!(out[2..].iter().all(|&b| b == 0));

        let clusters = Clusters {
            size: 512,
            phase: 0,
        };
        let mut unit = vec![0u8; 2 * SUB_BLOCK_SIZE];
        let decoded = decode_units(&input, 0, clusters, 0, &mut unit);
        assert_eq!(decoded.len, 2 * SUB_BLOCK_SIZE);
        assert_eq!(&unit[..2], b"ab");
        assert_eq!(&unit[SUB_BLOCK_SIZE..SUB_BLOCK_SIZE + 3], b"cd\0");
    }

    #[test]
    fn next_boundary_respects_the_phase() {
        let clusters = Clusters {
            size: 4096,
            phase: 1536,
        };
        assert_eq!(clusters.next_boundary(1536), 1536);
        assert_eq!(clusters.next_boundary(1537), 1536 + 4096);
        assert_eq!(clusters.next_boundary(0), 1536);
        assert_eq!(Clusters::all().count(), 15);
    }
}
