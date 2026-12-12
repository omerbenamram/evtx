//! Renders the start of a record from the record its template rendered before.
//!
//! Most records of a log start with the same `System` element: the same literals around the
//! same fixed-width values, most of them equal to the previous record's, then the event's
//! payload as one BinXML value. For such a record, a [`Plan`] holds what the previous record of
//! the same program and descriptors rendered before its payload, and which bytes each value
//! wrote there. The executor copies that text, writes again only the values whose bytes
//! changed, and runs the program's ops from the payload's on, as for any record.
//!
//! A plan covers a root instance whose values are all fixed-width scalars, pointer-width
//! integers, SIDs or NULLs, then one nonempty BinXML value. Their type decides whether they are
//! empty or NULL, their width is in their descriptors, and their text never needs escaping, so
//! with the same program and the same descriptors every op before the payload's does the same,
//! and writes the same bytes except for the values' text. The value formatter writes that text
//! as it would there. The preceding output is the only other input to those ops (a JSON comma
//! after `{`), and the plan checks it.

use crate::binxml::value_render::{StringEscapeMode, ValueRenderer};
use crate::binxml::value_variant::value_ty;
use crate::err::{EvtxError, Result};

use super::{RawSlot, TY_CLASS};

/// Most values before the payload, and most it rewrites. The `System` element has 17.
const MAX_VALUES: usize = 64;

/// Most bytes a plan keeps. The `System` element renders to about 1 KiB.
const MAX_TEXT: usize = 4096;

/// Most bytes of values before the payload that a plan keeps a copy of.
const MAX_RAW: usize = 4096;

/// Stop after this many runs without a replay. This allows some changes of layout
/// but avoids comparing and copying descriptors throughout a chunk of alternating layouts.
const MAX_MISSES: u8 = 16;

/// What the executor did with a root instance (see [`Plan::start`]).
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(super) enum Start {
    /// It wrote the plan's text, which covers this many ops.
    Replayed(usize),
    /// The instance qualifies: the plan records the values its ops write until
    /// [`Plan::finish`].
    Recording,
    Skipped,
}

/// One value the plan's text holds.
///
/// A value of 1 to 8 bytes with at least 8 bytes from its start to the payload compares as one
/// little-endian `u64` load masked to its own bytes. Its key and its text change together, and
/// only when a new value renders at the same width, so they always match. Any other value has
/// `mask == 0` and compares its bytes with the plan's copy of the recorded values, which never
/// changes, and nor does its text. Two values may share bytes, so each keeps its own.
struct Field {
    /// Its bytes, from the first value's.
    off: u16,
    len: u16,
    ty: u8,
    mode: StringEscapeMode,
    /// Its text in the plan's.
    start: u32,
    end: u32,
    /// The value that wrote that text, under `mask`.
    key: u64,
    mask: u64,
}

/// What the plan holds for the shape in `descriptors` and `after_brace`: a program with those
/// descriptors before its payload, and that output before the record.
///
/// A shape records on its second root instance in a row, so records whose shapes alternate,
/// or that each fall back between two, don't pay for a recording that never replays. With one
/// shape throughout, the first instance is `Seen`, the second records and the third replays.
/// After [`MAX_MISSES`] runs without a replay, the plan stops trying for the rest of its
/// chunk, so it no longer copies or compares descriptors on each change.
#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Empty,
    /// One instance had this shape. The next one with it still has to pass the checks on its
    /// values before it records.
    Seen(usize),
    /// The second instance tried to record. If the next still finds this state, the shape
    /// was ineligible or the recording made no plan, so skip the rest of its run.
    Tried(usize),
    /// The plan covers this shape.
    Ready(usize),
}

/// The start of the last record a program rendered, kept by the program cache whose indices it
/// holds, so that it never applies to another cache's programs. Its size is bounded: see
/// [`MAX_VALUES`], [`MAX_TEXT`] and [`MAX_RAW`].
#[derive(Default)]
pub(super) struct Plan {
    state: State,
    /// Runs started since the last replay. A fallback breaks a run but keeps this count.
    misses: u8,
    /// All descriptors but the payload's.
    descriptors: Vec<[u8; 4]>,
    /// Whether the output before the record ended with `{`.
    after_brace: bool,
    /// The ops its text covers: the payload's op is the next.
    cut: usize,
    text: Vec<u8>,
    /// The recorded values before the payload.
    raw: Vec<u8>,
    fields: Vec<Field>,
    /// While recording, where the record's output started and where its first value starts.
    origin: usize,
    base: u32,
}

#[cfg(test)]
thread_local! {
    /// Counts of replays, fields rewritten, and rewrites that changed length.
    pub(super) static REPLAYS: std::cell::Cell<[usize; 3]> = const { std::cell::Cell::new([0; 3]) };
}

#[cfg(test)]
fn count(what: usize) {
    REPLAYS.with(|counts| {
        let mut all = counts.get();
        all[what] += 1;
        counts.set(all);
    });
}

impl Plan {
    /// Drops the plan, any recording and the run of instances seen, as after a record that this
    /// lane didn't render or that failed.
    pub(super) fn clear(&mut self) {
        self.state = State::Empty;
    }

    /// The program the plan covers.
    #[cfg(test)]
    pub(super) fn covers(&self) -> Option<usize> {
        match self.state {
            State::Ready(prog) => Some(prog),
            _ => None,
        }
    }

    /// A root instance of `prog` starts, with `slots` and `descriptors` from its preflight.
    /// Writes the plan's text when it matches the instance; otherwise drops it, and records
    /// when the instance qualifies and follows one of its shape.
    #[inline(always)]
    pub(super) fn start(
        &mut self,
        prog: usize,
        slots: &[RawSlot],
        descriptors: &[[u8; 4]],
        data: &[u8],
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
    ) -> Result<Start> {
        if self.misses >= MAX_MISSES {
            return Ok(Start::Skipped);
        }
        let shape = (|| {
            let (payload, before) = slots.split_last()?;
            // The preflight makes a slot per descriptor, so the length check is only a guard.
            if !payload.is_binxml_payload()
                || before.len() > MAX_VALUES
                || descriptors.len() != slots.len()
            {
                return None;
            }
            let base = before.first().map_or(payload.off, |s| s.off);
            let values = data.get(base as usize..payload.off as usize)?;
            Some((before, base, values, descriptors.get(..before.len())?))
        })();
        let Some((before, base, values, leading)) = shape else {
            self.clear();
            return Ok(Start::Skipped);
        };
        let after_brace = out.last() == Some(&b'{');
        let same = |plan: &Self, p: usize| {
            p == prog && plan.after_brace == after_brace && plan.descriptors == leading
        };
        let seen = match self.state {
            State::Ready(p) if same(self, p) => {
                if let Err(err) = self.replay(values, vr, out) {
                    self.clear();
                    return Err(err);
                }
                self.misses = 0;
                return Ok(Start::Replayed(self.cut));
            }
            State::Tried(p) if same(self, p) => return Ok(Start::Skipped),
            State::Seen(p) => same(self, p),
            _ => false,
        };
        if !seen {
            self.misses += 1;
            self.state = State::Seen(prog);
            self.descriptors.clear();
            self.descriptors.extend_from_slice(leading);
            self.after_brace = after_brace;
            return Ok(Start::Skipped);
        }
        // Ineligible values rule out the entire run. Their types and widths are in the
        // descriptors, so only a different shape needs these checks again.
        self.state = State::Tried(prog);
        // NULL's class is `Sized`, but it has no text.
        let fixed =
            |s: &RawSlot| s.ty == value_ty::NULL || TY_CLASS[usize::from(s.ty)].plain_fixed_width();
        if values.len() > MAX_RAW || !before.iter().all(fixed) {
            return Ok(Start::Skipped);
        }
        self.raw.clear();
        self.raw.extend_from_slice(values);
        self.fields.clear();
        self.origin = out.len();
        self.base = base;
        Ok(Start::Recording)
    }

    /// While recording, value `s` wrote `out[from..to]`. `false` stops the recording.
    pub(super) fn record(
        &mut self,
        s: &RawSlot,
        from: usize,
        to: usize,
        mode: StringEscapeMode,
    ) -> bool {
        if s.ty == value_ty::NULL {
            return true; // no text, whatever its bytes
        }
        let field = (|| {
            let off = s.off.checked_sub(self.base)? as usize;
            let tail = self.raw.get(off..)?;
            // The cap bounds a template that writes its values more than once.
            if tail.len() < usize::from(s.len) || self.fields.len() >= MAX_VALUES {
                return None;
            }
            let (key, mask) = match tail.first_chunk::<8>() {
                Some(word) if (1..=8).contains(&s.len) => (
                    u64::from_le_bytes(*word),
                    u64::MAX >> (64 - 8 * u32::from(s.len)),
                ),
                _ => (0, 0),
            };
            Some(Field {
                off: u16::try_from(off).ok()?,
                len: s.len,
                ty: s.ty,
                mode,
                start: u32::try_from(from.checked_sub(self.origin)?).ok()?,
                end: u32::try_from(to.checked_sub(self.origin)?).ok()?,
                key,
                mask,
            })
        })();
        field.map(|field| self.fields.push(field)).is_some()
    }

    /// The recording reached op `cut`, which renders the payload, with the record's output in
    /// `out`. Without a plan, the rest of the shape's run doesn't record.
    pub(super) fn finish(&mut self, cut: usize, out: &[u8]) {
        let State::Tried(prog) = self.state else {
            return;
        };
        let Some(text) = out.get(self.origin..) else {
            return;
        };
        if cut == 0 || text.len() > MAX_TEXT {
            return;
        }
        self.text.clear();
        self.text.extend_from_slice(text);
        self.cut = cut;
        self.state = State::Ready(prog);
    }

    /// Writes the text for the values in `values`, the bytes before the payload. They have the
    /// plan's widths, so the same length as its copy.
    #[inline(never)]
    fn replay(&mut self, values: &[u8], vr: &mut ValueRenderer, out: &mut Vec<u8>) -> Result<()> {
        #[cfg(test)]
        count(0);
        // The plan's text written so far.
        let mut copied = 0;
        for field in &mut self.fields {
            let (off, len) = (usize::from(field.off), usize::from(field.len));
            let tail = values.get(off..).ok_or_else(stale)?;
            let new = tail.get(..len).ok_or_else(stale)?;
            let mut key = 0;
            if field.mask != 0 {
                key = u64::from_le_bytes(*tail.first_chunk::<8>().ok_or_else(stale)?);
                if (key ^ field.key) & field.mask == 0 {
                    continue;
                }
            } else if self.raw.get(off..off + len).ok_or_else(stale)? == new {
                continue;
            }
            let (start, end) = (field.start as usize, field.end as usize);
            out.extend_from_slice(self.text.get(copied..start).ok_or_else(stale)?);
            let from = out.len();
            vr.write_raw_value_text(out, field.ty, new, None, field.mode)?;
            let written = out.get(from..).ok_or_else(stale)?;
            #[cfg(test)]
            count(1);
            if written.len() != end - start {
                // The plan keeps the old key and text, so the next record writes it again.
                #[cfg(test)]
                count(2);
            } else if field.mask != 0 {
                let kept = self.text.get_mut(start..end).ok_or_else(stale)?;
                kept.copy_from_slice(written);
                field.key = key;
            }
            copied = end;
        }
        out.extend_from_slice(self.text.get(copied..).ok_or_else(stale)?);
        Ok(())
    }
}

/// A plan that doesn't fit its record, which its checks rule out. This error never reaches a
/// user. `exec_or_rollback` drops it and the record renders from its tree, as any record that
/// fails the compiled lane does.
#[cold]
pub(super) fn stale() -> EvtxError {
    EvtxError::FailedToCreateRecordModel("compiled prefix does not fit its record")
}

#[cfg(test)]
mod tests {
    use super::super::{NO_AUX, NO_NESTED};
    use super::*;

    /// A shape records on its second instance in a row and replays from its third. A recording
    /// without a plan stops only the rest of its shape's run, and anything that breaks a run
    /// (another shape, a record without a payload, or `clear`) makes the next shape start over.
    /// Repeated shape changes without a replay stop the plan for the rest of its chunk.
    #[test]
    fn a_shape_records_on_its_second_instance_in_a_row() {
        use Start::*;
        use value_ty::{BIN_XML, HEX_INT32, UINT32};
        let data: [u8; 6] = [1, 0, 0, 0, 0xAA, 0xBB];
        let slot = |off, len, ty| RawSlot {
            off,
            len,
            ty,
            nested: NO_NESTED,
            aux: NO_AUX,
        };
        let d1 = [[4, 0, UINT32, 0], [2, 0, BIN_XML, 0]];
        let d2 = [[4, 0, HEX_INT32, 0], [2, 0, BIN_XML, 0]];
        let s1 = [slot(0, 4, UINT32), slot(4, 2, BIN_XML)];
        let s2 = [slot(0, 4, HEX_INT32), slot(4, 2, BIN_XML)];
        let mut plan = Plan::default();
        let start = |plan: &mut Plan, prog: usize, slots: &[RawSlot], descriptors: &[[u8; 4]]| {
            let mut out = Vec::new();
            let s = plan.start(
                prog,
                slots,
                descriptors,
                &data,
                &mut ValueRenderer::new(),
                &mut out,
            );
            (s.unwrap(), out)
        };
        // Alternate the two layouts, starting with the given one.
        let alternate = |plan: &mut Plan, pairs: u8, order: &[_; 2]| {
            for _ in 0..pairs {
                for &(slots, desc) in order {
                    assert_eq!(start(plan, 7, slots, desc).0, Skipped);
                }
            }
        };
        let a = (&s1[..], &d1[..]);
        let b = (&s2[..], &d2[..]);
        // One shape: observed, recorded, then replayed.
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
        plan.finish(3, b"abc");
        assert_eq!(
            start(&mut plan, 7, &s1, &d1),
            (Replayed(3), b"abc".to_vec())
        );
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Replayed(3));
        // New descriptors drop the plan and are observed before they record.
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Skipped);
        assert_eq!(plan.covers(), None);
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Recording);
        // That recording never reached the payload, so the rest of the run doesn't record.
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Skipped);
        // That refusal doesn't block other descriptors.
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
        plan.finish(3, b"abc");
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Replayed(3));
        // Nor a new run of the refused ones, which records again on its second instance.
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Recording);
        plan.finish(3, b"xyz");
        assert_eq!(
            start(&mut plan, 7, &s2, &d2),
            (Replayed(3), b"xyz".to_vec())
        );
        // Another program with the same descriptors is another shape.
        assert_eq!(start(&mut plan, 8, &s2, &d2).0, Skipped);
        assert_eq!(start(&mut plan, 8, &s2, &d2).0, Recording);
        // Alternating shapes never record.
        alternate(&mut plan, MAX_MISSES / 2, &[a, b]);
        // The run of alternating shapes reached the limit for this chunk.
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        // The next chunk's plan starts fresh. A record without a payload breaks the run.
        let mut plan = Plan::default();
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1[..1], &d1[..1]).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        // So does a fallback or an error, before or during a recording.
        plan.clear();
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
        plan.clear();
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
        plan.finish(3, b"abc");
        assert_eq!(plan.covers(), Some(7));
        plan.clear();
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);

        // A long run with a string before the payload cannot record. It costs one miss
        // and still lets the next fixed-width run record and replay.
        let mut plan = Plan::default();
        let text = value_ty::UTF16_STRING;
        let strings = [slot(0, 4, text), slot(4, 2, BIN_XML)];
        let descriptors = [[4, 0, text, 0], [2, 0, BIN_XML, 0]];
        for _ in 0..=2 * MAX_MISSES {
            assert_eq!(start(&mut plan, 7, &strings, &descriptors).0, Skipped);
        }
        assert_eq!(plan.misses, 1);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
        plan.finish(3, b"abc");
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Replayed(3));

        // One shape short of the limit, a replay resets the count.
        let mut plan = Plan::default();
        alternate(&mut plan, MAX_MISSES / 2 - 1, &[a, b]);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
        plan.finish(3, b"abc");
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Replayed(3));
        alternate(&mut plan, MAX_MISSES / 2 - 1, &[b, a]);
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s2, &d2).0, Recording);
        // One more change reaches the limit.
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        // So do recordings that never make a plan, here with text over the limit, between
        // other shapes. A fallback doesn't restart the plan; the next chunk's starts fresh.
        let mut plan = Plan::default();
        for _ in 0..MAX_MISSES / 2 {
            assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
            assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
            plan.finish(3, &[b'x'; MAX_TEXT + 1]);
            assert_eq!(start(&mut plan, 7, &s2, &d2).0, Skipped);
        }
        plan.clear();
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        let mut plan = Plan::default();
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Skipped);
        assert_eq!(start(&mut plan, 7, &s1, &d1).0, Recording);
    }
}
