//! Compiled templates: the per-record fast path.
//!
//! Each cached definition compiles into a flat program of literal ranges and
//! value operations. The executors accept checked byte spans from the CLI or
//! retained, validated substitutions from the record iterator.
//!
//! Raw input needs descriptor preflight. Retained values only need program
//! compatibility checks: their types, bounds, nested templates and fragments
//! were validated before the record was yielded. Both sources share the same
//! executors and value formatters.
//!
//! Unsupported shapes use the materialized walker. The record API builds that
//! tree from retained values and fragments without parsing the record again;
//! the CLI materializes its raw input. Failed execution rolls output back
//! before falling back.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::Entry;
use std::hash::{BuildHasher, Hasher};
use std::sync::Arc;
use std::thread::LocalKey;

use ahash::AHashMap;
use bumpalo::Bump;

use crate::ChunkOffset;
use crate::ParserSettings;
use crate::binxml::ir::{
    IrTemplateCache, MAX_ELEMENT_DEPTH, TEMPLATE_DEFINITION_HEADER_SIZE, TemplateContent,
    TemplateStats, ValidatedValue, binxml_slice_offset_in, build_fragment_from_binxml_bytes,
    element_in_attr, read_template_definition_header_at, template_body_at,
};
use crate::binxml::name::read_name_link;
use crate::binxml::tokens::{
    Stream, TokenSink, ends_stream, read_template_instance_header, single_instance_offset,
    starts_with_element, walk_tokens,
};
use crate::binxml::value_render::{SHORT_ASCII_BYTES, StringEscapeMode, ValueRenderer};
use crate::binxml::value_variant::{BinXmlValue, BinXmlValueType, decode_ansi_value, value_ty};
use crate::err::{EvtxError, Result};
use crate::evtx_chunk::{EvtxChunk, RawRecord};
use crate::model::ir::{Attr, Element, ElementId, IrArena, IrTree, IrVec, Node, Placeholder, Text};
use crate::mta::{self, RenderingInfo, SystemFields};
use crate::utils::{ByteCursor, Utf16LeSlice, heap_size};
use prefix::{Plan, Start};
use text::TextCache;

mod prefix;
mod text;

const INDENT_WIDTH: u16 = 2;
const XML_DECL: &[u8] = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n";

/// Output past which rendering fails its record. Real records render to a few KiB, but a
/// crafted one can repeat a value or a name many times over, at every level of nesting, and
/// so render to a size exponential in its own. Every lane checks the size as it goes, so that
/// it stops close to the limit (the tree walkers where `XmlCompiler::check_size` says, the
/// compiled lanes before each instance and array item), and once the record is rendered. The
/// compiled lanes render each value once (see `each_slot_once`) from programs of at most
/// `MAX_PROGRAM_SIZE`.
pub(crate) const MAX_RECORD_OUTPUT: usize = 16 << 20;

/// Nodes one record may build and visit, which bounds its tree to about 30 MB. The samples'
/// records cost at most 198. Each instance of a template copies its elements, so a crafted
/// record can build a tree far larger than itself, and a tree can place a value's elements in
/// several places, which the walkers then visit once for each. Building charges the nodes it
/// creates: a template's nodes for each instance (an element the template shares once for
/// each copy), a value's top-level elements where they are placed, and an element's nodes for
/// each copy an array makes. Nodes parsed from the record's own bytes cost nothing: its size
/// bounds them. On a tree that shares elements (see `IrArena::shared`), the walkers also charge
/// their visits: an element costs one, plus one for each of its attributes, their value nodes
/// (charged as the walkers read them) and its children. A crafted record could otherwise make
/// them visit an element far more often than its output shows: an attribute with an empty
/// value renders nothing. On any other tree they visit each node once, and building paid for
/// it. The compiled lanes count only the templates and fragments they build: they render each
/// value once, from programs of bounded size, so their output bounds the rest of their work.
/// In `--separate-json-attributes` mode, which built a tree for every record before, they also
/// charge the nodes of that tree (see `JsonProgram::clone_cost`), so that the same records fail.
pub(crate) const MAX_RENDER_NODES: usize = 1 << 18;

/// Output one pass over a chunk's records may render, failed records' included. Records share
/// their chunk's templates, so a crafted chunk can hold hundreds of small records that each
/// render close to `MAX_RECORD_OUTPUT`, and both chunk renderers hold a chunk's output until
/// its last record. The samples' chunks render at most 234 KB and cost at most 16,545 nodes.
const MAX_CHUNK_OUTPUT: usize = 4 * MAX_RECORD_OUTPUT;

/// Nodes one pass over a chunk's records may build and visit (see `MAX_CHUNK_OUTPUT`).
const MAX_CHUNK_NODES: usize = 4 * MAX_RENDER_NODES;

/// Most literal bytes a compiled program may hold. Real templates compile to a few KiB, but a
/// crafted one can give thousands of elements one long name.
const MAX_PROGRAM_SIZE: usize = 1 << 20;

/// Most bytes the programs compiled for one chunk may write, failed compilations included.
/// Real chunks compile a few KiB, but each place a crafted record nests an instance in can
/// compile its template again, for that place's indentation.
const MAX_CHUNK_PROGRAMS: usize = 16 << 20;

/// Most bytes the cross-chunk program store keeps (see `ProgramStore`).
const MAX_STORED_PROGRAMS: usize = 64 << 20;

/// Deepest element nesting the tree walkers render, recursing once per level: the cap on
/// one BinXML stream. Values nest streams, so a crafted record could otherwise be tens of
/// thousands of elements deep and overflow the stack. The compiled lanes don't recurse per
/// element, so they still render records nested deeper through up to
/// `MAX_FAST_LANE_NESTING` instances in instances.
const MAX_RENDER_DEPTH: u16 = MAX_ELEMENT_DEPTH as u16;

/// What rendering one record, or compiling one program, may still spend.
#[derive(Clone)]
pub(crate) struct Budget {
    /// How long the output may grow (see [`MAX_RECORD_OUTPUT`] and [`MAX_PROGRAM_SIZE`]).
    out_limit: usize,
    /// Nodes the record may still build and visit (see [`MAX_RENDER_NODES`]), shared by all
    /// it builds and walks: its content at parse time, the fragments a compiled lane builds
    /// and walks, and the record's tree.
    nodes: Cell<usize>,
}

impl Budget {
    /// The budget of a record whose output starts at `start`.
    pub(crate) fn new(start: usize) -> Self {
        Budget {
            out_limit: start + MAX_RECORD_OUTPUT,
            nodes: Cell::new(MAX_RENDER_NODES),
        }
    }

    /// The budget of compiling a program (see [`MAX_PROGRAM_SIZE`]).
    fn program() -> Self {
        Budget {
            out_limit: MAX_PROGRAM_SIZE,
            ..Budget::new(0)
        }
    }

    /// Fails once the output has grown past the limit, to `len` bytes.
    #[inline(always)]
    fn check(&self, len: usize) -> Result<()> {
        if len > self.out_limit {
            return Err(output_too_large());
        }
        Ok(())
    }

    /// Charges a visit of `element` (see [`MAX_RENDER_NODES`]).
    fn visit(&mut self, element: &Element<'_>) -> Result<()> {
        let nodes = self.nodes.get_mut();
        *nodes = nodes
            .checked_sub(visit_cost(element))
            .ok_or_else(too_many_nodes)?;
        Ok(())
    }

    /// Charges reading `nodes` nodes. The next visit fails once the budget is spent.
    fn charge(&mut self, nodes: usize) {
        let left = self.nodes.get_mut();
        *left = left.saturating_sub(nodes);
    }

    /// Charges building `nodes` nodes, before they are built (see [`MAX_RENDER_NODES`]).
    pub(crate) fn build(&self, nodes: usize) -> Result<()> {
        let left = self.nodes.get().checked_sub(nodes);
        self.nodes.set(left.ok_or_else(too_many_nodes)?);
        Ok(())
    }
}

/// What one pass over a chunk's records may still spend (see [`MAX_CHUNK_OUTPUT`]).
#[derive(Debug)]
pub(crate) struct ChunkBudget {
    out: Cell<usize>,
    nodes: Cell<usize>,
}

impl Default for ChunkBudget {
    fn default() -> Self {
        ChunkBudget {
            out: Cell::new(MAX_CHUNK_OUTPUT),
            nodes: Cell::new(MAX_CHUNK_NODES),
        }
    }
}

impl ChunkBudget {
    /// Builds a record's content with `build` before it is rendered, given a whole record's
    /// budget while the chunk has that much left, and charges the chunk the nodes it built.
    /// Returns the content with the nodes the record has left, for `render`.
    pub(crate) fn build<T>(&self, build: impl FnOnce(&Budget) -> Result<T>) -> Result<(T, usize)> {
        self.admit(MAX_RENDER_NODES)?;
        let budget = Budget::new(0);
        let built = build(&budget);
        let left = budget.nodes.get();
        self.nodes
            .set(self.nodes.get().saturating_sub(MAX_RENDER_NODES - left));
        Ok((built?, left))
    }

    /// Renders a record into `out` with `render`, given a whole record's output and the `nodes`
    /// it has left (all of [`MAX_RENDER_NODES`] unless `build` built it) while the chunk has
    /// that much left, and charges the chunk what it took: the bytes it left in `out`, a failed
    /// record's partial output included, and the nodes it built and visited. Callers discard a
    /// failed record's output.
    pub(crate) fn render<T>(
        &self,
        nodes: usize,
        out: &mut Vec<u8>,
        render: impl FnOnce(&Budget, &mut Vec<u8>) -> Result<T>,
    ) -> Result<T> {
        self.admit(nodes)?;
        let start = out.len();
        let budget = Budget {
            nodes: Cell::new(nodes),
            ..Budget::new(start)
        };
        let rendered = render(&budget, out);
        let written = out.len().saturating_sub(start);
        self.out.set(self.out.get().saturating_sub(written));
        let spent = nodes - budget.nodes.get();
        self.nodes.set(self.nodes.get().saturating_sub(spent));
        rendered
    }

    /// Fails unless the chunk has a whole record's output and `nodes` nodes left, so that a
    /// record's errors are its own.
    fn admit(&self, nodes: usize) -> Result<()> {
        if self.out.get() < MAX_RECORD_OUTPUT || self.nodes.get() < nodes {
            return Err(chunk_spent());
        }
        Ok(())
    }
}

/// What a tree walker charges for visiting `element`, before it reads the values of its
/// attributes: see [`MAX_RENDER_NODES`].
fn visit_cost(element: &Element<'_>) -> usize {
    1 + element.attrs.len() + element.children.len()
}

/// A `lits` byte range, or a range of a program's `SlotTable::deps` or attribute parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LitRange(u32, u32);

impl LitRange {
    /// A fixed-size copy avoids a call to memcpy for most short literals.
    /// Only copy ahead within the literal pool and already reserved output
    /// space. Truncate immediately so only the requested bytes are visible.
    #[inline(always)]
    fn write(self, lits: &[u8], out: &mut Vec<u8>) {
        const SHORT: usize = 32;
        let len = self.1 as usize - self.0 as usize;
        if len <= SHORT
            && out.capacity() - out.len() >= SHORT
            && let Some(chunk) = lits[self.0 as usize..].first_chunk::<SHORT>()
        {
            let end = out.len() + len;
            out.extend_from_slice(chunk);
            out.truncate(end);
        } else {
            out.extend_from_slice(self.of(lits));
        }
    }

    /// The literal bytes (or other items) this range denotes.
    fn of<T>(self, items: &[T]) -> &[T] {
        &items[self.0 as usize..self.1 as usize]
    }
}

/// Moves `ops` past its next `len` ops: what a guard op (`XOp::Depends`, `JOp::Depends` and
/// the like) skips when it leaves an element out.
fn skip<T>(ops: &mut std::slice::Iter<'_, T>, len: u32) {
    if let Some(last) = (len as usize).checked_sub(1) {
        ops.nth(last);
    }
}
/// A `Preflight::slots` index range (one instance's slots).
type SlotRange = (u32, u32);

/// What `NameCounts` needs of its list, a `Vec` or an [`IrVec`].
trait List<T>: std::ops::DerefMut<Target = [T]> {
    fn push(&mut self, item: T);
    fn reserve_exact(&mut self, additional: usize);
    fn truncate(&mut self, len: usize);
}

macro_rules! impl_list {
    ($($list:ty),*) => {$(
        impl<T> List<T> for $list {
            #[inline(always)]
            fn push(&mut self, item: T) {
                <$list>::push(self, item);
            }
            #[inline(always)]
            fn reserve_exact(&mut self, additional: usize) {
                <$list>::reserve_exact(self, additional);
            }
            #[inline(always)]
            fn truncate(&mut self, len: usize) {
                <$list>::truncate(self, len);
            }
        }
    )*};
}
impl_list!(Vec<T>, IrVec<'_, T>);

/// Duplicate-key `_N` suffix counter. Shared by the JSON compiler (compile
/// time) and the materialized layer (per record) so the rule cannot drift.
/// The first names go in a list, as many as real elements have, the rest in a
/// map: a crafted element can have thousands of children of as many names.
///
/// It counts the names of one object at a time. `open` begins one inside it, and
/// `close` goes back to it. The list is a stack that all the open objects share: the innermost
/// has the end of it, from `start`.
///
/// The walker's list is in the chunk's arena, because it runs for each record. The counts that
/// run once for a template (the compiler's, and [`data_names_may_repeat`]) use a `Vec`: in the
/// arena each would stay until the chunk is done.
#[derive(Default)]
struct NameCounts<K, L = Vec<(K, u32)>> {
    list: L,
    start: usize,
    map: Option<Box<AHashMap<K, u32>>>,
}

/// What `NameCounts` keeps of an object while one inside it is open.
struct OuterNames<K> {
    start: usize,
    map: Option<Box<AHashMap<K, u32>>>,
}

impl<K: Copy + Eq + std::hash::Hash, L: List<(K, u32)>> NameCounts<K, L> {
    /// Names the list holds for one object.
    const LIST_LEN: usize = 16;

    /// Counts into `list`, which is empty.
    fn new(list: L) -> Self {
        NameCounts {
            list,
            start: 0,
            map: None,
        }
    }

    /// Begins an object inside the current one, with no names yet.
    #[inline(always)]
    fn open(&mut self) -> OuterNames<K> {
        OuterNames {
            start: std::mem::replace(&mut self.start, self.list.len()),
            map: self.map.take(),
        }
    }

    /// Ends the current object and goes back to `outer`, which `open` gave.
    #[inline(always)]
    fn close(&mut self, outer: OuterNames<K>) {
        self.list.truncate(self.start);
        self.start = outer.start;
        self.map = outer.map;
    }

    /// 0 the first time `name` is seen (no suffix), then 1, 2, … for repeats.
    #[inline(always)]
    fn next_suffix(&mut self, name: K) -> u32 {
        let names = &mut self.list[self.start..];
        if let Some((_, count)) = names.iter_mut().find(|(seen, _)| *seen == name) {
            *count += 1;
            return *count - 1;
        }
        if names.len() < Self::LIST_LEN {
            if self.list.is_empty() {
                // One allocation: growing the list as it fills takes three.
                self.list.reserve_exact(Self::LIST_LEN);
            }
            self.list.push((name, 1));
            return 0;
        }
        let count = self.map.get_or_insert_default().entry(name).or_insert(0);
        *count += 1;
        *count - 1
    }

    /// How many times `name` was seen.
    fn count(&self, name: K) -> u32 {
        match (self.list[self.start..].iter()).find(|(seen, _)| *seen == name) {
            Some((_, count)) => *count,
            None => self
                .map
                .as_ref()
                .and_then(|map| map.get(&name))
                .copied()
                .unwrap_or(0),
        }
    }

    /// Each name seen, with how many times.
    fn iter(&self) -> impl Iterator<Item = (K, u32)> + '_ {
        let map = self.map.iter().flat_map(|map| map.iter());
        self.list[self.start..]
            .iter()
            .copied()
            .chain(map.map(|(&name, &count)| (name, count)))
    }
}

/// The keys of one JSON object, so that no two members share one: an object whose members
/// repeat a key reads as fewer members than it has. Shared by the JSON compiler and the
/// materialized layer so the rule cannot drift.
///
/// A name that repeats is numbered (`D`, `D_1`, `D_2`). A numbered key can be a name too: of
/// `D`, `D` and `D_1`, the last can't be `D_1` again, and is `D_1_1`. So a name takes its
/// next number until its key is new. (Its numbers only go up: one that was passed over is
/// not tried again.)
///
/// Counting each name is enough until a key could be made two ways, which takes a name that
/// ends as a made key does (`_1`, `_attributes`) or a key that isn't an element's name. From
/// then on each key written is kept.
///
/// These are the keys of one object at a time, the innermost that is open, as for `NameCounts`.
/// The names are in the chunk's arena, so that an object costs no call to the allocator.
struct Keys<'k> {
    names: NameCounts<&'k [u8], IrVec<'k, (&'k [u8], u32)>>,
    /// Whether a member counted in `names` has an attributes key.
    attributes: bool,
    kept: Option<Box<KeptKeys>>,
}

/// What `Keys` keeps of an object while one inside it is open.
struct OuterKeys<'k> {
    names: OuterNames<&'k [u8]>,
    attributes: bool,
    kept: Option<Box<KeptKeys>>,
}

impl<'k> Keys<'k> {
    fn new_in(bump: &'k Bump) -> Self {
        Keys {
            names: NameCounts::new(IrVec::new_in(bump)),
            attributes: false,
            kept: None,
        }
    }

    /// Begins an object inside the current one, with no keys yet.
    #[inline(always)]
    fn open(&mut self) -> OuterKeys<'k> {
        OuterKeys {
            names: self.names.open(),
            attributes: std::mem::take(&mut self.attributes),
            kept: self.kept.take(),
        }
    }

    /// Ends the current object and goes back to `outer`, which `open` gave.
    #[inline(always)]
    fn close(&mut self, outer: OuterKeys<'k>) {
        self.names.close(outer.names);
        self.attributes = outer.attributes;
        self.kept = outer.kept;
    }

    /// Whether every object that `open` began was ended with `close`, and the outermost one
    /// has no keys: so after a walk that opened one object for each one it wrote.
    fn all_closed(&self) -> bool {
        self.names.start == 0
            && self.names.list.is_empty()
            && self.names.map.is_none()
            && self.kept.is_none()
    }

    /// The number to write after the element name `name`, so that `name_N` isn't a key of the
    /// object yet, nor `name_N_attributes` when the member has that key too (in
    /// separate-attributes mode); 0 for no number. Those keys are the object's from here on.
    #[inline(always)]
    fn suffix(&mut self, name: &'k [u8], attributes: bool) -> u32 {
        if self.kept.is_none() && !ends_as_a_made_key(name) {
            self.attributes |= attributes;
            return self.names.next_suffix(name);
        }
        self.suffix_of_any(name, attributes)
    }

    /// `suffix` for a key of any kind, `name` being its bytes as written.
    fn suffix_of_any(&mut self, name: &[u8], attributes: bool) -> u32 {
        let (names, any_attributes) = (&self.names, self.attributes);
        let kept = self.kept.get_or_insert_with(|| {
            // The keys so far: each name, numbered as often as it repeated. Which of them
            // have an attributes key isn't known, so all are taken to.
            let mut kept = Box::new(KeptKeys::default());
            for (name, count) in names.iter() {
                for _ in 0..count {
                    kept.suffix(name, any_attributes);
                }
            }
            kept
        });
        kept.suffix(name, attributes)
    }

    /// Keeps `key`, which the object has under that name whatever else it holds.
    fn reserve(&mut self, key: &[u8]) {
        self.suffix_of_any(key, false);
    }
}

/// The keys of an object, by their hashes. (Two keys with one hash would cost a key a number
/// it didn't need, and nothing else.)
#[derive(Default)]
struct KeptKeys {
    /// How many numbers each name has taken or passed over.
    numbers: NameCounts<u64>,
    seen: NameCounts<u64>,
}

/// Format `suffix` into `buf` and return the ASCII digit slice.
#[inline]
fn suffix_digits(mut suffix: u32, buf: &mut [u8; 10]) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (suffix % 10) as u8;
        suffix /= 10;
        if suffix == 0 {
            return &buf[at..];
        }
    }
}

#[inline(always)]
fn write_suffix(out: &mut Vec<u8>, suffix: u32) {
    if suffix > 0 {
        push_suffix_digits(out, suffix);
    }
}

#[cold]
#[inline(never)]
fn push_suffix_digits(out: &mut Vec<u8>, suffix: u32) {
    out.push(b'_');
    let mut buf = [0u8; 10];
    out.extend_from_slice(suffix_digits(suffix, &mut buf));
}

/// Write `[_<suffix>]":` after an already-written `"<name>`.
#[inline(always)]
fn finish_json_key(out: &mut Vec<u8>, suffix: u32) {
    write_suffix(out, suffix);
    out.extend_from_slice(b"\":");
}

/// Write `"<name>[_<suffix>]` to `out`: a member's key without its closing quote, which a
/// separate-attributes member follows with `_attributes"`.
#[inline(always)]
fn write_member_stem(out: &mut Vec<u8>, name: &[u8], suffix: u32) {
    out.push(b'"');
    out.extend_from_slice(name);
    write_suffix(out, suffix);
}

/// Write `"<name>[_<suffix>]":` to `out`.
#[inline(always)]
fn write_json_key(out: &mut Vec<u8>, name: &[u8], suffix: u32) {
    write_member_stem(out, name, suffix);
    out.extend_from_slice(b"\":");
}

impl KeptKeys {
    const EMPTY: u64 = 0xcbf2_9ce4_8422_2325;

    /// FNV-1a, a byte at a time: the hash of a key is the hash of its parts in turn.
    fn hash(mut hash: u64, bytes: &[u8]) -> u64 {
        for &byte in bytes {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    fn suffix(&mut self, name: &[u8], attributes: bool) -> u32 {
        let name = Self::hash(Self::EMPTY, name);
        loop {
            let number = self.numbers.next_suffix(name);
            let key = match number {
                0 => name,
                _ => {
                    let mut digits = [0; 10];
                    Self::hash(Self::hash(name, b"_"), suffix_digits(number, &mut digits))
                }
            };
            let attributes = attributes.then(|| Self::hash(key, b"_attributes"));
            if self.seen.count(key) > 0 || attributes.is_some_and(|key| self.seen.count(key) > 0) {
                continue;
            }
            self.seen.next_suffix(key);
            if let Some(key) = attributes {
                self.seen.next_suffix(key);
            }
            return number;
        }
    }
}

/// Whether `name` ends as a key made from another name does: in `_` and digits, as a numbered
/// key, or as the key of a member's attributes.
#[inline(always)]
fn ends_as_a_made_key(name: &[u8]) -> bool {
    // Few names end in a digit or an `s`: the last byte settles the rest.
    matches!(name.last(), Some(b'0'..=b'9' | b's'))
        && (ends_in_a_number(name) || name.ends_with(b"_attributes"))
}

/// A `Data` element's name, the nodes of its `Name` attribute, for numbering the names that
/// repeat in a container. Names compare by their nodes: a template's literal names, and the
/// copies of one element an array substitution makes, are equal when their text is.
#[derive(Clone, Copy)]
struct DataName<'t, 'a> {
    nodes: &'t [Node<'a>],
    /// Of the nodes' kinds and text, which equal nodes share, so that most names compare by it.
    hash: u64,
}

impl<'t, 'a> DataName<'t, 'a> {
    fn new(nodes: &'t [Node<'a>]) -> Self {
        let mut hash = 0_u64;
        for node in nodes {
            let (kind, text): (u64, &[u8]) = match node {
                Node::Text(Text::Utf16(text)) => (1, text.as_bytes()),
                Node::Value(BinXmlValue::StringType(text)) => (2, text.as_bytes()),
                Node::Text(Text::Utf8(text)) => (3, text.as_bytes()),
                Node::Value(BinXmlValue::AnsiStringType(text)) => (4, text.as_bytes()),
                _ => (0, &[]),
            };
            // The length and the first and last 8 bytes, which few names share.
            let ends = match text.len() {
                len @ 8.. => {
                    let word = |at: usize| {
                        u64::from_le_bytes(text[at..at + 8].try_into().expect("8 bytes"))
                    };
                    word(0) ^ word(len - 8).rotate_left(29)
                }
                _ => text
                    .iter()
                    .fold(0, |word, &byte| word << 8 | u64::from(byte)),
            };
            let word = ends ^ kind ^ (text.len() as u64) << 48;
            // FxHash's step.
            hash = (hash.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        DataName { nodes, hash }
    }
}

impl PartialEq for DataName<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && self.nodes == other.nodes
    }
}

impl Eq for DataName<'_, '_> {}

impl std::hash::Hash for DataName<'_, '_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

/// Whether `element` is a data container whose named `Data` children may need a number to
/// have a key of their own: its template repeats a name, a substitution names one, a
/// substitution is a child, which can be `Data`, another element is a member beside them (a
/// `Data` without a name or with other attributes is one), or a name isn't plain text, or
/// starts as the keys `#attributes` and `#text` do. Records whose
/// arena doesn't say so render without keeping their keys (see [`IrArena::repeated_names`]),
/// since most never repeat one.
pub(crate) fn data_names_may_repeat(arena: &IrArena<'_>, element: &Element<'_>) -> bool {
    if !is_data_container_name(element.name.as_str()) {
        return false;
    }
    let mut names = NameCounts::new(Vec::new());
    let mut named = false;
    let mut other_elements = false;
    for node in &element.children {
        let child = match node {
            Node::Placeholder(_) => return true,
            Node::Element(id) => arena.get(*id),
            _ => None,
        };
        let Some(child) = child else { continue };
        if !is_data_element_name(child.name.as_str()) {
            other_elements = true;
            continue;
        }
        // What the walk makes of a `Data` (see `JsonCompiler::named_data_plain`) depends on
        // which of its attributes have text. Only the plain shapes are told apart here: a
        // `Data` with no attributes, which is left out or written as an element, and one
        // whose only attribute is its name. For any other, keys are kept.
        let name = match &child.attrs[..] {
            [] => {
                other_elements = true;
                continue;
            }
            [attr] if attr.name.as_str() == "Name" => &attr.value[..],
            _ => return true,
        };
        named = true;
        let plain = match name {
            // Unpaired surrogates all render as U+FFFD: two names can then be one key.
            [Node::Text(Text::Utf16(text))] => {
                let text = text.as_bytes();
                !text.is_empty()
                    && !text.starts_with(b"#\0")
                    && !text
                        .chunks_exact(2)
                        .any(|unit| (0xd8..=0xdf).contains(&unit[1]))
            }
            _ => false,
        };
        if !plain || names.next_suffix(DataName::new(name)) > 0 {
            return true;
        }
    }
    named && other_elements
}

/// A `Data` element's `Name` attribute: the nodes of its value.
fn data_name<'t, 'a>(element: &'t Element<'a>) -> Option<&'t [Node<'a>]> {
    element
        .attrs
        .iter()
        .find(|a| a.name.as_str() == "Name")
        .map(|a| &a.value[..])
}

/// What a `Data` child is in a container's named form, where a `Data` with a name is a member
/// under that name, with its text for a value.
enum NamedData<'t, 'a> {
    /// The member `name: text`.
    Named(&'t [Node<'a>]),
    /// Left out: it has no name, no text and no attributes.
    Nothing,
    /// A `Data` the form would lose part of, one with text and no name or with attributes
    /// beside its name: a member as any other element is, `Data: …`.
    Element,
}

/// The object `JsonCompiler::element_body_plain` is writing.
struct BodyPlain<'t> {
    in_data_container: bool,
    /// One non-empty `Data[@Name]` selects the named form for the container's `Data`.
    should_flatten_named_data: bool,
    /// The container's `Data` children in the positional form, written with the first.
    positional_data_count: usize,
    positional_data_emitted: bool,
    wrote_any: bool,
    /// The keys of the object this one is in. `JsonCompiler::keys` has this one's.
    outer_keys: OuterKeys<'t>,
    /// The `Data` children left in the run the last named one began, written with it.
    skip: usize,
}

/// What `JsonCompiler::member_value_plain` writes after the key `member_key_plain` wrote.
enum MemberPlain {
    /// Nothing: the child isn't a member, or it holds only its attributes' member.
    None,
    /// A named `Data` element's value, or with the next `run - 1`, which share its name, theirs
    /// in an array.
    Data { run: usize },
    /// The container's `Data` children in the positional form, this many.
    PositionalData(usize),
    /// An element's value.
    Element { container: bool },
    /// An element's value without its attributes, which went to their own member.
    ElementNoAttrs { container: bool },
}

/// A slot, with what the list that holds it says about it (see [`SlotTable`]).
type SlotEntry = (u16, u16);

/// The slots a program lists, by what they are listed for. They share one allocation: most
/// lists have an entry or two, or none.
#[derive(Debug)]
pub(crate) struct SlotTable {
    /// The lists one after the other, in the order of the fields below, which hold where each
    /// ends. `deps` is the rest.
    entries: Vec<SlotEntry>,
    elems_end: u32,
    constraints_end: u32,
    expand_end: u32,
    guarded_end: u32,
}

impl SlotTable {
    /// `(slot, child_indent)` for every slot rendered in element position; the pre-flight uses
    /// this to resolve nested-instance programs up front.
    #[inline(always)]
    fn elems(&self) -> &[(u16, u16)] {
        &self.entries[..self.elems_end as usize]
    }

    /// What the pre-flight checks of the slots' values.
    #[inline(always)]
    fn constraints(&self) -> impl Iterator<Item = SlotConstraint> {
        self.entries[self.elems_end as usize..self.constraints_end as usize]
            .iter()
            .map(|&entry| SlotConstraint::from_entry(entry))
    }

    /// Whether `slot` is one whose ops handle string arrays (element repetition /
    /// positional-Data aggregation; arrays anywhere else bail).
    fn expands(&self, slot: u16) -> bool {
        self.entries[self.constraints_end as usize..self.expand_end as usize]
            .iter()
            .any(|&(expand, _)| expand == slot)
    }

    /// Whether a guard op skips the ops of `slot` when it leaves their element out.
    fn guards(&self, slot: u16) -> bool {
        self.entries[self.expand_end as usize..self.guarded_end as usize]
            .binary_search_by_key(&slot, |&(guarded, _)| guarded)
            .is_ok()
    }

    /// The values that `XOp::LeftOut` and `JOp::LeftOut` ops test, which `deps` ranges index.
    fn deps(&self) -> &[SlotEntry] {
        &self.entries[self.guarded_end as usize..]
    }

    fn heap_size(&self) -> usize {
        heap_size(&self.entries)
    }
}

/// The lists of a [`SlotTable`] while a program compiles.
#[derive(Default)]
struct SlotLists {
    elems: Vec<SlotEntry>,
    constraints: Vec<SlotEntry>,
    expand: Vec<SlotEntry>,
    guarded: Vec<SlotEntry>,
    deps: Vec<SlotEntry>,
}

impl SlotLists {
    fn to_table(&self) -> SlotTable {
        let lists = [
            &self.elems,
            &self.constraints,
            &self.expand,
            &self.guarded,
            &self.deps,
        ];
        let mut entries = Vec::with_capacity(lists.iter().map(|list| list.len()).sum());
        let [elems_end, constraints_end, expand_end, guarded_end, _] = lists.map(|list| {
            entries.extend_from_slice(list);
            entries.len() as u32
        });
        SlotTable {
            entries,
            elems_end,
            constraints_end,
            expand_end,
            guarded_end,
        }
    }
}

/// One compiled op. `slot` indexes the instance's substitution array.
#[derive(Debug, Clone, Copy)]
enum XOp {
    /// Emit `lits[range]`.
    Lit(LitRange),
    /// `open` and the next `len` ops write an element that depends on `slot` (its
    /// DependencyId): skip them when that value is NULL, which leaves the element out (MS-EVEN6
    /// 2.2.12).
    Depends { slot: u16, len: u32, open: LitRange },
    /// `open` and the next `len` ops write an element whose children are elements that each
    /// depend on a value, `deps` (a range of the program's `SlotTable::deps`): when every one
    /// is NULL, all of them are left out, so write `empty`, the element as `<Tag ...></Tag>`,
    /// instead.
    LeftOut {
        deps: LitRange,
        len: u32,
        empty: LitRange,
        open: LitRange,
    },
    /// Escaped value text in an always-emitted context (attribute value with
    /// static non-empty parts). No emptiness branch.
    Val { slot: u16, in_attr: bool },
    /// ` name="` + escaped value + `"`, all omitted when the value is
    /// empty-ish (mirrors `attribute_value_is_empty`: optionality ignored).
    AttrVal { slot: u16, pre: LitRange },
    /// `prefix`, literal text that ends with `<Tag ...attrs>` (fused with this op to save a
    /// dispatch), then the single placeholder content, branching on the runtime slot class:
    /// Skip -> `tail_text`, so the element is `<Tag></Tag>`; text-ish -> text + `tail_text`;
    /// element -> newline + nested/frag at `indent + 2` + `tail_elem`.
    ///
    /// When `expand` is true (an attribute-less `<Data>` element), `prefix` holds only the
    /// element's own open tag so a string-array slot can repeat `prefix + item + tail_text` per
    /// item (mirroring `array_expand` over the materialized tree).
    Body {
        slot: u16,
        optional: bool,
        /// The element depends on its own value: left out, `prefix` and all, when that value
        /// is NULL. `prefix` is then the element's own.
        dependent: bool,
        /// Attribute-less `<Data>` array-expansion site (`prefix` is solely `<indent><Data>`).
        expand: bool,
        indent: u16,
        prefix: LitRange,
        tail_text: LitRange,
        tail_elem: LitRange,
    },
    /// Placeholder in element-child position under a statically line-formed
    /// parent. Skip -> nothing; element -> nested/frag at `indent`;
    /// text-ish -> `ind` + text + newline.
    ChildSlot {
        slot: u16,
        optional: bool,
        indent: u16,
        ind: LitRange,
    },
}

impl XOp {
    /// The slot this op renders.
    fn slot(&self) -> Option<u16> {
        match self {
            // These test values without rendering them.
            XOp::Lit(_) | XOp::Depends { .. } | XOp::LeftOut { .. } => None,
            XOp::Val { slot, .. }
            | XOp::AttrVal { slot, .. }
            | XOp::Body { slot, .. }
            | XOp::ChildSlot { slot, .. } => Some(*slot),
        }
    }
}

impl CompiledOp for XOp {
    fn buffers() -> &'static LocalKey<Cell<Buffers<Self>>> {
        &XML_BUFFERS
    }

    fn lit(r: LitRange) -> Self {
        XOp::Lit(r)
    }

    fn as_lit(&self) -> Option<LitRange> {
        match self {
            XOp::Lit(r) => Some(*r),
            _ => None,
        }
    }

    fn depends(slot: u16, len: u32, open: LitRange) -> Self {
        XOp::Depends { slot, len, open }
    }

    fn depend_on(&mut self, dependency: u16) -> bool {
        match self {
            XOp::Body {
                slot, dependent, ..
            } if *slot == dependency => {
                *dependent = true;
                true
            }
            _ => false,
        }
    }
}

/// A compiled template program for one (def offset, base indent, root?) key.
pub(crate) struct XmlProgram {
    lits: Vec<u8>,
    ops: Vec<XOp>,
    indent_on: bool,
    slots: SlotTable,
    /// The root element's name, in `lits`.
    root_name: LitRange,
    system_fields: Option<SystemFields>,
}

/// Per-chunk programs have stable indices, so records borrow them without
/// cloning the cross-chunk Arc. `None` caches failed compilations.
pub(crate) struct ProgramCache<P> {
    by_key: AHashMap<(u32, u16, bool), Option<usize>>,
    programs: Vec<Arc<P>>,
    /// Bytes this chunk's compilations may still write (see [`MAX_CHUNK_PROGRAMS`]).
    budget: usize,
    /// The start of the last record these programs rendered from its bytes, for the next.
    plan: RefCell<Plan>,
}

impl<P> Default for ProgramCache<P> {
    fn default() -> Self {
        Self {
            by_key: AHashMap::default(),
            programs: Vec::new(),
            budget: MAX_CHUNK_PROGRAMS,
            plan: RefCell::default(),
        }
    }
}

impl<P> ProgramCache<P> {
    /// A cache with room for `templates` programs before it grows.
    pub(crate) fn with_capacity(templates: usize) -> Self {
        Self {
            by_key: AHashMap::with_capacity(templates),
            programs: Vec::with_capacity(templates),
            ..Self::default()
        }
    }

    fn insert(&mut self, key: (u32, u16, bool), program: Option<Arc<P>>) -> Option<usize> {
        let index = program.map(|program| {
            let index = self.programs.len();
            self.programs.push(program);
            index
        });
        self.by_key.insert(key, index);
        index
    }
}

/// Cross-chunk program store: templates are identical across chunks (same
/// GUID + size + definition bytes), so programs compile once per file/parser
/// instead of once per chunk. Shared across worker threads.
#[derive(Default)]
pub(crate) struct ProgramStore {
    /// Name references per template body (`None`: never shared).
    names: std::sync::RwLock<AHashMap<TemplateKey, Option<NameRefs>>>,
    xml: Shard<XmlProgram>,
    json: Shard<JsonProgram>,
    hasher: ahash::RandomState,
    /// Bytes the maps hold, counted as entries go in (see [`MAX_STORED_PROGRAMS`]).
    stored: std::sync::atomic::AtomicUsize,
}

/// Template identity: GUID, data size, body-bytes hash.
type TemplateKey = ([u8; 16], u32, u64);

/// The names a body resolves in one chunk: hash of the name entries the body
/// does not hold, and the definition offset when its parse depends on it.
type NamesKey = (u64, Option<u32>);

/// Content identity of a compiled program: template identity and the names
/// it resolves, plus the compile parameters.
type StoreKey = (TemplateKey, NamesKey, u16, bool);

type Shard<P> = std::sync::RwLock<AHashMap<StoreKey, Option<Arc<P>>>>;

impl ProgramStore {
    /// Content identity of the template at `def_offset` in `chunk`.
    fn key(&self, chunk: &EvtxChunk<'_>, def_offset: u32) -> Option<(TemplateKey, NamesKey)> {
        let data = chunk.data;
        let header = read_template_definition_header_at(data, def_offset).ok()?;
        let body = template_body_at(data, def_offset, &header).ok()?;
        let template = (header.guid, header.data_size, self.hasher.hash_one(body));
        // Read guard dropped before the write below; hashing runs unlocked.
        let known = self
            .names
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&template)
            .cloned();
        let refs = match known {
            Some(refs) => refs,
            None => {
                let refs = NameRefs::of(chunk, def_offset, body.len());
                let size = refs.as_ref().map_or(0, NameRefs::heap_size);
                self.insert(&self.names, template, refs.clone(), size);
                refs
            }
        }?;
        Some((template, refs.key(data, def_offset, &self.hasher)?))
    }

    /// Stores `value`, which holds `size` bytes besides its entry, under `key` in `map`, unless
    /// the store is full. Once it is, each chunk compiles the templates it uses itself.
    fn insert<K: Eq + std::hash::Hash, V>(
        &self,
        map: &std::sync::RwLock<AHashMap<K, V>>,
        key: K,
        value: V,
        size: usize,
    ) {
        let size = std::mem::size_of::<(K, V)>() + size;
        let mut map = map
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Another chunk may have stored it since the read: count it once.
        if let Entry::Vacant(entry) = map.entry(key)
            && self.reserve(size)
        {
            entry.insert(value);
        }
    }

    /// Whether the store may take `size` more bytes, counting them if so.
    // `fetch_update` is deprecated for `try_update`, which is newer than the toolchain the
    // release builds use.
    #[allow(deprecated)]
    fn reserve(&self, size: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        (self.stored)
            .fetch_update(Relaxed, Relaxed, |stored| {
                stored
                    .checked_add(size)
                    .filter(|&total| total <= MAX_STORED_PROGRAMS)
            })
            .is_ok()
    }
}

/// The names a template body references. Bodies name elements by chunk
/// offset, often outside the body, so equal bodies in two chunks can resolve
/// different names.
#[derive(Clone)]
struct NameRefs {
    /// Where the body was walked. Name offsets are absolute and a name at
    /// a body position is parsed inline, so the same bytes elsewhere parse
    /// the same only if no referenced name moves into or out of the body.
    body: std::ops::Range<usize>,
    /// Some name starts inside `body`.
    inside: bool,
    /// Names whose entries the body does not wholly hold.
    outside: Arc<[ChunkOffset]>,
}

/// Collects the names of a template body, each once, as [`walk_tokens`] reads it.
struct NameWalk(Vec<ChunkOffset>);

impl NameWalk {
    fn name(&mut self, offset: ChunkOffset) -> Result<()> {
        if !self.0.contains(&offset) {
            self.0.push(offset);
        }
        Ok(())
    }
}

impl NameRefs {
    /// `None` when the body does not parse within its bounds, or embeds
    /// BinXML (whose names and templates are not tracked).
    fn of(chunk: &EvtxChunk<'_>, def_offset: u32, len: usize) -> Option<Self> {
        thread_local! {
            static NAMES: Cell<Vec<ChunkOffset>> = Cell::default();
        }
        let start = def_offset as usize + TEMPLATE_DEFINITION_HEADER_SIZE;
        let body = start..start + len;
        let bump = bumpalo::Bump::new();
        // Cut at the body end: a token read past it uses bytes the key misses.
        let src = Stream {
            data: chunk.data.get(..body.end)?,
            ..Stream::chunk(chunk, &bump)
        };
        let mut walk = NameWalk(take_buffer(&NAMES));
        let walked = walk_tokens(src, start, len, true, &mut walk);
        let NameWalk(mut names) = walk;
        let inside = names
            .iter()
            .any(|&offset| body.contains(&(offset as usize)));
        // Entries wholly inside the body are covered by the body hash.
        names.retain(|&offset| {
            name_entry(chunk.data, offset)
                .is_none_or(|e| (offset as usize) < body.start || e.end > body.end)
        });
        let refs = walked.is_ok().then(|| NameRefs {
            body,
            inside,
            outside: names.as_slice().into(),
        });
        put_buffer(&NAMES, emptied(names));
        refs
    }

    /// The names the body at `def_offset` resolves in `data`.
    fn key(&self, data: &[u8], def_offset: u32, hasher: &ahash::RandomState) -> Option<NamesKey> {
        let start = def_offset as usize + TEMPLATE_DEFINITION_HEADER_SIZE;
        let body = start..start + self.body.len();
        if body != self.body
            && (self.inside || self.outside.iter().any(|&o| body.contains(&(o as usize))))
        {
            return None;
        }
        let mut state = hasher.build_hasher();
        for &offset in &*self.outside {
            state.write(&data[name_entry(data, offset)?]);
        }
        Some((state.finish(), self.inside.then_some(def_offset)))
    }

    /// About how many bytes it allocated, for `ProgramStore::reserve`.
    fn heap_size(&self) -> usize {
        // An `Arc` keeps its two counts with what it holds.
        2 * std::mem::size_of::<usize>() + std::mem::size_of_val(&*self.outside)
    }
}

/// The rendered part (length + UTF-16 chars) of the string-table entry at
/// `offset`, after its link.
fn name_entry(data: &[u8], offset: ChunkOffset) -> Option<std::ops::Range<usize>> {
    let mut cursor = ByteCursor::with_pos(data, offset as usize).ok()?;
    read_name_link(&mut cursor).ok()?;
    let start = cursor.pos();
    let len = cursor.u16_named("name_len").ok()?;
    cursor.take_bytes(2 * usize::from(len), "name").ok()?;
    Some(start..cursor.pos())
}

impl<'a> TokenSink<'a> for NameWalk {
    fn open_start(&mut self, name: ChunkOffset, _dependency: Option<u16>) -> Result<()> {
        self.name(name)
    }
    fn attribute(&mut self, name: ChunkOffset) -> Result<()> {
        self.name(name)
    }
    fn entity_ref(&mut self, name: ChunkOffset) -> Result<()> {
        self.name(name)
    }
    fn pi_target(&mut self, name: ChunkOffset) -> Result<()> {
        self.name(name)
    }
    fn value(&mut self, value: BinXmlValue<'a>) -> Result<()> {
        match value {
            BinXmlValue::BinXmlType(_) => Err(EvtxError::FailedToCreateRecordModel(
                "embedded BinXML in template body",
            )),
            _ => Ok(()),
        }
    }
}

impl std::fmt::Debug for ProgramStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgramStore").finish_non_exhaustive()
    }
}

/// Per-format shard access used by `get_or_compile`.
pub(crate) trait StoredProgram: TemplateProgram {
    fn shard(store: &ProgramStore) -> &Shard<Self>;
    /// Tag the record rendered at `out[start..]` as carved (CLI output).
    fn mark_recovered(out: &mut Vec<u8>, start: usize);
    /// Render `fragment` as the last child of the `Event` element rendered at `out[start..]`,
    /// as `render_tree` renders it in the tree. `false` when `out` does not end with that
    /// element or the fragment fails to render, and the caller discards `out[start..]`.
    fn append_to_event(
        fragment: &IrTree<'_>,
        settings: &ParserSettings,
        start: usize,
        out: &mut Vec<u8>,
    ) -> bool;
}

impl StoredProgram for XmlProgram {
    fn shard(store: &ProgramStore) -> &Shard<Self> {
        &store.xml
    }
    fn mark_recovered(out: &mut Vec<u8>, start: usize) {
        if out[start..].starts_with(XML_DECL) {
            let at = start + XML_DECL.len();
            out.splice(at..at, b"<!-- recovered -->\n".iter().copied());
        }
    }
    fn append_to_event(
        fragment: &IrTree<'_>,
        settings: &ParserSettings,
        start: usize,
        out: &mut Vec<u8>,
    ) -> bool {
        let indent = settings.should_indent();
        let close: &[u8] = if indent { b"</Event>\n" } else { b"</Event>" };
        if !out[start..].ends_with(close) {
            return false;
        }
        // The fragment goes before the closing tag.
        out.truncate(out.len() - close.len());
        let rendered = render_fragment_xml(
            fragment.arena(),
            &[fragment.root()],
            INDENT_WIDTH,
            indent,
            &Budget::new(start),
            out,
        );
        out.extend_from_slice(close);
        rendered.is_ok()
    }
}

impl StoredProgram for JsonProgram {
    fn mark_recovered(out: &mut Vec<u8>, start: usize) {
        if out.get(start) == Some(&b'{') {
            let mark: &[u8] = if out.get(start + 1) == Some(&b'\n') {
                b"\n  \"recovered\": true,"
            } else {
                b"\"recovered\":true,"
            };
            out.splice(start + 1..start + 1, mark.iter().copied());
        }
    }
    fn append_to_event(
        fragment: &IrTree<'_>,
        _settings: &ParserSettings,
        start: usize,
        out: &mut Vec<u8>,
    ) -> bool {
        // `{"Event":{...}}`: the fragment becomes the last member of `Event`.
        if !out[start..].ends_with(b"}}") {
            return false;
        }
        out.truncate(out.len() - 2);
        let mut c = JsonCompiler::new(
            Some(fragment),
            std::mem::take(out),
            false,
            Budget::new(start),
            fragment.arena().bump(),
        );
        let rendered = c.render_member_plain();
        debug_assert!(rendered.is_err() || c.keys.all_closed());
        *out = c.core.lits;
        out.extend_from_slice(b"}}");
        rendered.is_ok()
    }
    fn shard(store: &ProgramStore) -> &Shard<Self> {
        &store.json
    }
}

/// Per-chunk render state for the per-record APIs (`EvtxRecord::into_*`).
/// Fully owned (programs carry their own bytes), so `EvtxChunk` can hold it
/// behind a `RefCell` without self-referential lifetimes.
#[derive(Default)]
pub(crate) struct RenderCaches {
    pub(crate) xml: XmlProgramCache,
    pub(crate) json: JsonProgramCache,
    // Reusable plan contains only indices; records retain their own values.
    nested: Vec<Option<Instance<usize>>>,
}

impl std::fmt::Debug for RenderCaches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderCaches")
            .field("xml_programs", &self.xml.by_key.len())
            .field("json_programs", &self.json.by_key.len())
            .finish()
    }
}
pub(crate) type XmlProgramCache = ProgramCache<XmlProgram>;
pub(crate) type JsonProgramCache = ProgramCache<JsonProgram>;

/// Per-slot validity constraint checked by the pre-flight (record falls back
/// when violated), so executors stay infallible.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SlotConstraint {
    /// Slot must not be a non-empty embedded BinXml value (0x21).
    ForbidElem(u16),
    /// Slot must be a (single-instance) embedded BinXml value or empty.
    ElemOrEmpty(u16),
}

impl SlotConstraint {
    /// As a [`SlotTable`] lists it.
    fn entry(self) -> SlotEntry {
        match self {
            Self::ForbidElem(slot) => (slot, 0),
            Self::ElemOrEmpty(slot) => (slot, 1),
        }
    }

    #[inline(always)]
    fn from_entry((slot, kind): SlotEntry) -> Self {
        match kind {
            0 => Self::ForbidElem(slot),
            _ => Self::ElemOrEmpty(slot),
        }
    }

    fn slot(self) -> u16 {
        match self {
            Self::ForbidElem(slot) | Self::ElemOrEmpty(slot) => slot,
        }
    }

    // As a call, this costs a record more than its checks do.
    #[inline(always)]
    fn violated(self, is_elem: bool, empty: impl FnOnce() -> bool) -> bool {
        match self {
            Self::ForbidElem(_) => is_elem,
            Self::ElemOrEmpty(_) => !is_elem && !empty(),
        }
    }
}

/// What the generic pre-flight needs from a compiled program.
pub(crate) trait TemplateProgram: Sized {
    /// Whether the executor can render non-instance BinXml fragments in
    /// element position (via a materialized fallback).
    const ALLOW_GENERIC_FRAGS: bool;
    /// Whether the program renders `--separate-json-attributes` and so charges the nodes of
    /// the tree it replaces (see `JsonProgram::clone_cost`), which a rollback refunds.
    fn separate_attributes(&self) -> bool {
        false
    }
    /// The slots the program lists (see [`SlotTable`]).
    fn slots(&self) -> &SlotTable;
    /// The table's constraints on the slots' values, for a format that has any.
    fn constraints(&self) -> impl Iterator<Item = SlotConstraint> {
        std::iter::empty()
    }
    /// The template's root element name.
    fn root_name(&self) -> &[u8];
    /// Where the program's records keep their `System` fields, when an `.MTA` file is set.
    /// `None` otherwise, and for templates whose records need their tree built for them.
    fn system_fields(&self) -> Option<&SystemFields>;
    /// Compile `tree`, taking the bytes written, whether it compiles or not, from `budget`.
    fn compile(
        tree: &IrTree<'_>,
        has_literal_array: bool,
        base_indent: u16,
        is_root: bool,
        settings: &ParserSettings,
        budget: &mut usize,
    ) -> Option<Self>;
    /// About how many bytes the program holds, for `ProgramStore::reserve` and the chunk's
    /// `ProgramCache::budget`.
    fn size(&self) -> usize;
    /// Run a prepared instance. Errors may leave partial output.
    fn exec<'a, V: ValueSource<'a>>(
        instance: Instance<V::Scope>,
        progs: &ProgramCache<Self>,
        values: &V,
        chunk: &'a EvtxChunk<'a>,
        cache: Option<&mut IrTemplateCache<'a>>,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
    ) -> Result<()>;
    /// The materialized walker for this format (the slow lane), within the record's `budget`.
    fn render_tree(
        tree: &IrTree<'_>,
        settings: &ParserSettings,
        budget: &Budget,
        out: &mut Vec<u8>,
    ) -> Result<()>;
}

impl TemplateProgram for XmlProgram {
    const ALLOW_GENERIC_FRAGS: bool = true;
    #[inline(always)]
    fn slots(&self) -> &SlotTable {
        &self.slots
    }
    fn root_name(&self) -> &[u8] {
        self.root_name.of(&self.lits)
    }
    fn system_fields(&self) -> Option<&SystemFields> {
        self.system_fields.as_ref()
    }
    fn compile(
        tree: &IrTree<'_>,
        has_literal_array: bool,
        base_indent: u16,
        is_root: bool,
        settings: &ParserSettings,
        budget: &mut usize,
    ) -> Option<Self> {
        compile_xml_template(
            tree,
            has_literal_array,
            base_indent,
            is_root,
            settings,
            budget,
        )
    }
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + heap_size(&self.lits)
            + heap_size(&self.ops)
            + self.slots.heap_size()
            + (self.system_fields.as_ref()).map_or(0, SystemFields::heap_size)
    }
    fn exec<'a, V: ValueSource<'a>>(
        instance: Instance<V::Scope>,
        progs: &ProgramCache<Self>,
        values: &V,
        chunk: &'a EvtxChunk<'a>,
        cache: Option<&mut IrTemplateCache<'a>>,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        exec(instance, progs, values, chunk, cache, vr, out)
    }
    /// The single-walker slow lane (irregular records, after
    /// materialization), writing straight into `out`. Byte-compatible with
    /// the cached-program lane by construction: it IS the same walk, with
    /// zero placeholder sites.
    fn render_tree(
        tree: &IrTree<'_>,
        settings: &ParserSettings,
        budget: &Budget,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        out.extend_from_slice(XML_DECL);
        render_fragment_xml(
            tree.arena(),
            &[tree.root()],
            0,
            settings.should_indent(),
            budget,
            out,
        )
    }
}

// ---------------------------------------------------------------------------
// Compilation (template definition IR -> program)
// ---------------------------------------------------------------------------

/// Ops emitted by [`CompilerCore`]: literal runs and `Depends` guards.
trait CompiledOp: Copy + 'static {
    /// Where the thread keeps the buffers that programs of these ops compile in.
    fn buffers() -> &'static LocalKey<Cell<Buffers<Self>>>;
    fn lit(r: LitRange) -> Self;
    fn as_lit(&self) -> Option<LitRange>;
    fn dummy_depends() -> Self {
        Self::depends(0, 0, LitRange(0, 0))
    }
    fn depends(slot: u16, len: u32, open: LitRange) -> Self;
    fn depend_on(&mut self, slot: u16) -> bool;
}

/// A thread's buffers that hold more than this are freed after the compilation that grew them.
/// A template of the samples needs a few KiB at most.
const MAX_KEPT_BUFFER: usize = 64 << 10;

/// `v` without its items, and without its memory when that is more than a thread keeps.
fn emptied<T>(mut v: Vec<T>) -> Vec<T> {
    if heap_size(&v) > MAX_KEPT_BUFFER {
        return Vec::new();
    }
    v.clear();
    v
}

/// Takes the thread's buffer, which leaves an empty one until [`put_buffer`]. Neither fails
/// when the thread is ending and has none: a buffer is then only not reused.
fn take_buffer<T: Default>(key: &'static LocalKey<Cell<T>>) -> T {
    key.try_with(Cell::take).unwrap_or_default()
}

fn put_buffer<T>(key: &'static LocalKey<Cell<T>>, buffer: T) {
    let _ = key.try_with(|kept| kept.set(buffer));
}

/// What a program compiles in. Each thread keeps these for its next program, which copies what
/// it keeps to allocations of its size.
struct Buffers<Op> {
    lits: Vec<u8>,
    ops: Vec<Op>,
    parts: Vec<JAttrPart>,
    slots: SlotLists,
    used: Vec<u16>,
}

impl<Op> Default for Buffers<Op> {
    fn default() -> Self {
        Buffers {
            lits: Vec::new(),
            ops: Vec::new(),
            parts: Vec::new(),
            slots: SlotLists::default(),
            used: Vec::new(),
        }
    }
}

impl<Op> Buffers<Op> {
    fn emptied(self) -> Self {
        Buffers {
            lits: emptied(self.lits),
            ops: emptied(self.ops),
            parts: emptied(self.parts),
            slots: SlotLists {
                elems: emptied(self.slots.elems),
                constraints: emptied(self.slots.constraints),
                expand: emptied(self.slots.expand),
                guarded: emptied(self.slots.guarded),
                deps: emptied(self.slots.deps),
            },
            used: emptied(self.used),
        }
    }
}

thread_local! {
    static XML_BUFFERS: Cell<Buffers<XOp>> = Cell::default();
    static JSON_BUFFERS: Cell<Buffers<JOp>> = Cell::default();
}

/// Shared literal buffer, op buffer, guard helpers, and budget tracking for
/// [`XmlCompiler`] and [`JsonCompiler`].
struct CompilerCore<Op> {
    lits: Vec<u8>,
    ops: Vec<Op>,
    /// The attributes of `JOp::Elem` ops.
    parts: Vec<JAttrPart>,
    slots: SlotLists,
    /// Start of the not-yet-flushed literal run (`lits[run_start..]`).
    run_start: usize,
    vr: ValueRenderer,
    /// What the walk may still spend: how long `lits` may grow, and the nodes it may visit.
    budget: Budget,
    /// Whether the tree shares elements, so that the walk counts the nodes it visits (see
    /// [`MAX_RENDER_NODES`]).
    shared: bool,
    /// The slots that the ops render, for [`each_slot_once`].
    used: Vec<u16>,
}

impl<Op: CompiledOp> CompilerCore<Op> {
    fn new(lits: Vec<u8>, budget: Budget, shared: bool) -> Self {
        CompilerCore {
            lits,
            ops: Vec::new(),
            parts: Vec::new(),
            slots: SlotLists::default(),
            run_start: 0,
            vr: ValueRenderer::new(),
            budget,
            shared,
            used: Vec::new(),
        }
    }

    /// Compiles in the thread's buffers, which [`Self::end`] gives back.
    fn start(&mut self) {
        // Named one by one, so that a buffer left out here doesn't compile.
        let Buffers {
            lits,
            ops,
            parts,
            slots,
            used,
        } = take_buffer(Op::buffers());
        self.lits = lits;
        self.ops = ops;
        self.parts = parts;
        self.slots = slots;
        self.used = used;
        self.lits.reserve(512);
        self.ops.reserve(32);
    }

    /// Ends the compilation that [`Self::start`] began.
    fn end(self) {
        let buffers = Buffers {
            lits: self.lits,
            ops: self.ops,
            parts: self.parts,
            slots: self.slots,
            used: self.used,
        };
        put_buffer(Op::buffers(), buffers.emptied());
    }

    /// Fails once `lits` has grown past the budget. Checked before each element, after each one
    /// with element children (their closing tags would add up), before each attribute and each
    /// node of a value or of content, and once the walk is done: one name or node renders to a
    /// few hundred KiB at most, but a materialized tree shares a value's elements among the
    /// places it is used in, and a template can give one element thousands of attributes that
    /// share a long name, or use a long value thousands of times.
    fn check_size(&self) -> Result<()> {
        self.budget.check(self.lits.len())
    }

    /// Charges a visit of `element` on a tree that shares elements, then checks the size.
    fn visit(&mut self, element: &Element<'_>) -> Result<()> {
        if self.shared {
            self.budget.visit(element)?;
        }
        self.check_size()
    }

    fn flush_lit_run(&mut self) {
        let end = self.lits.len();
        if end > self.run_start {
            self.ops
                .push(Op::lit(LitRange(self.run_start as u32, end as u32)));
        }
        self.run_start = end;
    }

    /// End the literal run and return it, for an op that writes it itself.
    fn take_lit_run(&mut self) -> LitRange {
        let run = LitRange(self.run_start as u32, self.lits.len() as u32);
        self.run_start = self.lits.len();
        run
    }

    /// Emit bytes via `f` as a side range (not part of any literal run).
    /// The current run must be flushed first.
    fn side_range(&mut self, f: impl FnOnce(&mut Vec<u8>)) -> LitRange {
        debug_assert_eq!(self.run_start, self.lits.len(), "unflushed lit run");
        f(&mut self.lits);
        self.take_lit_run()
    }

    /// Start ops that a guard op will skip: flush the literal run, so that they start an
    /// op of their own, and hold the guard's place, which this returns.
    fn open_guard(&mut self) -> usize {
        self.flush_lit_run();
        // Skips nothing until `close_guard` replaces it.
        self.ops.push(Op::dummy_depends());
        self.ops.len() - 1
    }

    /// End the ops that the guard at `at` skips, and put it there: `guard` makes it from
    /// their number and the literal they start with, which the guard writes itself to save
    /// a dispatch.
    fn close_guard(&mut self, at: usize, guard: impl FnOnce(u32, LitRange) -> Op) {
        self.flush_lit_run();
        let open = match self.ops.get(at + 1).and_then(Op::as_lit) {
            Some(open) => {
                self.ops.remove(at + 1);
                open
            }
            None => LitRange(0, 0),
        };
        let len = (self.ops.len() - at - 1) as u32;
        self.ops[at] = guard(len, open);
    }

    /// End the ops that the guard at `at` leaves out when the value at `slot` is NULL. A
    /// lone op that can leave itself out takes the guard's place instead.
    fn close_depends(&mut self, at: usize, slot: u16) {
        self.flush_lit_run();
        if let [op] = &mut self.ops[at + 1..]
            && op.depend_on(slot)
        {
            self.ops.remove(at);
        } else {
            self.close_guard(at, |len, open| Op::depends(slot, len, open));
        }
    }

    /// Push the dependencies of `element`'s children to `deps`, and return their range.
    fn children_deps(&mut self, arena: &IrArena<'_>, element: &Element<'_>) -> LitRange {
        let start = self.slots.deps.len() as u32;
        for node in &element.children {
            if let Node::Element(id) = node
                && let Some(dependency) = arena.get(*id).and_then(|e| e.dependency)
            {
                self.slots.deps.push((dependency, 0));
            }
        }
        LitRange(start, self.slots.deps.len() as u32)
    }

    /// Flush the pending literal run and put the root's name after it, for the program.
    fn root_name(&mut self, root: &Element<'_>) -> LitRange {
        self.flush_lit_run();
        self.side_range(|lits| lits.extend_from_slice(root.name.as_str().as_bytes()))
    }
}

/// Whether every element child of `element` depends on a value (and it has one), so that an
/// instance can leave them all out. `Err` when it also has other children, which could leave a
/// layout the compiled lanes don't follow: those templates take the tree walkers.
fn children_all_depend(
    arena: &IrArena<'_>,
    element: &Element<'_>,
) -> std::result::Result<bool, Bail> {
    let (mut elements, mut dependent) = (0, 0);
    for node in &element.children {
        if let Node::Element(id) = node {
            elements += 1;
            dependent += usize::from(arena.get(*id).is_some_and(|e| e.dependency.is_some()));
        }
    }
    let all = elements > 0 && dependent == elements;
    if all && elements < element.children.len() {
        return Err(Bail);
    }
    Ok(all)
}

struct Bail;

/// An element that `XmlCompiler::compile_start` left open for its children on lines of their
/// own: where its open tag ends in `lits`, and, when those children can all be left out, the
/// index of its `XOp::LeftOut` placeholder in `ops` and where its open tag starts in `lits`.
struct OpenElement {
    open_end: usize,
    left_out: Option<(usize, usize)>,
}

struct XmlCompiler<'t, 'a> {
    arena: &'t IrArena<'a>,
    core: CompilerCore<XOp>,
    indent_on: bool,
    /// Walking a fully materialized tree (slow lane / fragments): placeholder
    /// sites are errors instead of ops, and any error is a real record error.
    /// When false (template compilation), any error just means "not cacheable".
    materialized: bool,
}

impl<'t, 'a> XmlCompiler<'t, 'a> {
    fn new(
        arena: &'t IrArena<'a>,
        lits: Vec<u8>,
        indent_on: bool,
        materialized: bool,
        budget: Budget,
    ) -> Self {
        XmlCompiler {
            arena,
            core: CompilerCore::new(lits, budget, arena.shared()),
            indent_on,
            materialized,
        }
    }
}

/// Compile-lane bail sentinel (mapped to `None` by `compile_xml_template`).
fn bail_err() -> EvtxError {
    model_err("compiled-template bail")
}

fn unresolved_placeholder() -> EvtxError {
    model_err("unresolved placeholder in tree")
}

fn element_in_text() -> EvtxError {
    model_err("unexpected element node in text context")
}

fn unresolved_nested_json() -> EvtxError {
    model_err("unresolved nested instance in compiled JSON")
}

#[cold]
fn output_too_large() -> EvtxError {
    const _: () = assert!(MAX_RECORD_OUTPUT == 16 << 20, "update the message");
    model_err("record renders to more than 16 MiB")
}

#[cold]
fn nested_too_deeply() -> EvtxError {
    model_err("rendered elements nested too deeply")
}

#[cold]
fn too_many_nodes() -> EvtxError {
    const _: () = assert!(MAX_RENDER_NODES == 1 << 18, "update the message");
    model_err("record renders more than 2^18 nodes")
}

#[cold]
fn chunk_spent() -> EvtxError {
    model_err("earlier records of the chunk spent its render budget")
}

/// What a reference to one of the five entities XML defines stands for.
fn predefined_entity(name: &str) -> Option<&'static str> {
    match name {
        "quot" => Some("\""),
        "apos" => Some("'"),
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        _ => None,
    }
}

fn model_err(msg: &'static str) -> EvtxError {
    EvtxError::FailedToCreateRecordModel(msg)
}

/// Compile a cached template definition into an XML program. Returns `None`
/// for shapes the op set doesn't model.
fn compile_xml_template(
    tree: &IrTree<'_>,
    has_literal_array: bool,
    base_indent: u16,
    is_root: bool,
    settings: &ParserSettings,
    budget: &mut usize,
) -> Option<XmlProgram> {
    if has_literal_array {
        return None;
    }
    let mut c = XmlCompiler::new(
        tree.arena(),
        Vec::new(),
        settings.should_indent(),
        false,
        Budget::program(),
    );
    c.core.start();
    if is_root {
        c.core.lits.extend_from_slice(XML_DECL);
    }
    let compiled = c.compile_element(tree.root(), base_indent);
    let written = c.core.lits.len() + std::mem::size_of_val(c.core.ops.as_slice());
    let program = match compiled {
        Ok(())
            if c.core.check_size().is_ok()
                && each_slot_once(&mut c.core.used, c.core.ops.iter().filter_map(XOp::slot)) =>
        {
            let root_name = c.core.root_name(tree.root_element());
            let guarded = &mut c.core.slots.guarded;
            for (at, op) in c.core.ops.iter().enumerate() {
                if let XOp::Depends { len, .. } | XOp::LeftOut { len, .. } = op {
                    let skipped = &c.core.ops[at + 1..][..*len as usize];
                    guarded.extend(skipped.iter().filter_map(XOp::slot).map(|slot| (slot, 0)));
                }
            }
            guarded.sort_unstable();
            guarded.dedup();
            // Programs live as long as their chunk or the parse: no spare capacity.
            Some(XmlProgram {
                lits: c.core.lits.to_vec(),
                ops: c.core.ops.to_vec(),
                indent_on: c.indent_on,
                slots: c.core.slots.to_table(),
                root_name,
                system_fields: settings.get_mta().and_then(|_| SystemFields::of(tree)),
            })
        }
        _ => None,
    };
    c.core.end();
    *budget = budget.saturating_sub(program.as_ref().map_or(written, XmlProgram::size));
    program
}

/// Whether no slot repeats. The compiled lanes render each value in one place: a nested
/// instance's program is compiled for that place (its indentation), and a value used in
/// several places at every level of nesting renders a number of times exponential in the
/// record's size. Templates that use a value twice (none in the samples) render through the
/// tree walkers, which share the value's elements and check the output's size as they go.
///
/// `used` is an empty buffer for the `slots`.
fn each_slot_once(used: &mut Vec<u16>, slots: impl Iterator<Item = u16>) -> bool {
    used.extend(slots);
    let uses = used.len();
    used.sort_unstable();
    used.dedup();
    used.len() == uses
}

/// `render_fragment_xml` behind one pointer, keeping the executor's call at six arguments.
#[inline(never)]
fn render_fragment_roots_xml(
    arena: &IrArena<'_>,
    roots: &&[ElementId],
    indent: u16,
    indent_on: bool,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<()> {
    render_fragment_xml(arena, roots, indent, indent_on, budget, out)
}

/// Render a materialized fragment's top-level elements at `indent` (executor cold path),
/// within the record's `budget`.
fn render_fragment_xml(
    arena: &IrArena<'_>,
    roots: &[ElementId],
    indent: u16,
    indent_on: bool,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<()> {
    let mut c = XmlCompiler::new(arena, std::mem::take(out), indent_on, true, budget.clone());
    let res = roots
        .iter()
        .try_for_each(|&root| c.compile_element(root, indent))
        .and_then(|()| c.core.check_size());
    debug_assert!(c.core.ops.is_empty(), "materialized walk produced ops");
    budget.nodes.set(c.core.budget.nodes.get());
    *out = c.core.lits;
    res
}

#[inline(always)]
fn write_indent(out: &mut Vec<u8>, indent_on: bool, level: u16) {
    if indent_on {
        out.extend(std::iter::repeat_n(b' ', level as usize));
    }
}

#[inline(always)]
fn write_newline(out: &mut Vec<u8>, indent_on: bool) {
    if indent_on {
        out.push(b'\n');
    }
}

#[inline(always)]
fn write_close_tag(out: &mut Vec<u8>, name: &[u8], indent_on: bool) {
    out.extend_from_slice(b"</");
    out.extend_from_slice(name);
    out.push(b'>');
    write_newline(out, indent_on);
}

impl<'t, 'a> XmlCompiler<'t, 'a> {
    fn element_ref(&self, id: ElementId) -> &'t Element<'a> {
        self.arena.get(id).expect("invalid element id")
    }

    #[inline(always)]
    fn indent_str(&mut self, level: u16) {
        write_indent(&mut self.core.lits, self.indent_on, level);
    }

    fn newline(&mut self) {
        write_newline(&mut self.core.lits, self.indent_on);
    }

    /// Compiles an element. Each level of a deep tree keeps this frame on the stack, and a debug
    /// build's 2 MiB thread holds 512 levels only while it stays small, so the walk of children
    /// on lines of their own, the only part that recurses, is all that compiles here.
    fn compile_element(&mut self, id: ElementId, indent: u16) -> Result<()> {
        let element = self.element_ref(id);
        let Some(open) = self.compile_start(element, indent)? else {
            return Ok(());
        };
        for node in &element.children {
            match node {
                Node::Element(child) => self.compile_child(*child, indent + INDENT_WIDTH)?,
                node => self.compile_line(node, indent + INDENT_WIDTH)?,
            }
        }
        self.compile_end(element, indent, open)
    }

    /// Compiles an element up to its children on lines of their own and returns where it stands,
    /// for `compile_element` to walk them, or compiles all of it and returns `None`.
    fn compile_start(
        &mut self,
        element: &'t Element<'a>,
        indent: u16,
    ) -> Result<Option<OpenElement>> {
        self.core.visit(element)?;

        // Attribute-less single-hole `<Data>` elements are the array
        // expansion sites: flush before the open tag so `Body::prefix` holds
        // only `<indent><Data>` and can repeat per array item.
        let expand = !self.materialized
            && element.attrs.is_empty()
            && is_data_element_name(element.name.as_str())
            && matches!(
                classify_children(element),
                ChildrenKind::SinglePlaceholder(_)
            );

        // Children that each depend on a value can all be left out, which leaves the element
        // empty: `XOp::LeftOut` then writes it so, as the tree walker does. It copies the open
        // tag for that, which therefore can't hold values.
        let left_out = if !self.materialized
            && !expand
            && children_all_depend(self.arena, element).map_err(|Bail| bail_err())?
        {
            if has_placeholder_attr(element) {
                return Err(bail_err());
            }
            Some((self.core.open_guard(), self.core.lits.len()))
        } else {
            None
        };

        if expand {
            self.core.flush_lit_run();
        }

        // Note: even placeholder-free subtrees are walked here (not delegated
        // to the materialized emitter): template-scope layout classification
        // (scan rule) differs from the materialized rule for present-but-empty
        // literal children, and this walk is the template-lane source of truth.
        self.indent_str(indent);
        self.core.lits.push(b'<');
        self.core
            .lits
            .extend_from_slice(element.name.as_str().as_bytes());

        for attr in &element.attrs {
            self.core.check_size()?;
            self.compile_attr(attr)?;
        }

        match classify_children(element) {
            ChildrenKind::SinglePlaceholder(ph) => {
                if self.materialized {
                    return Err(unresolved_placeholder());
                }
                let name = element.name.as_str().as_bytes();
                self.core.lits.push(b'>');
                let prefix = self.core.take_lit_run();
                let indent_on = self.indent_on;
                let tail_text = self
                    .core
                    .side_range(|lits| write_close_tag(lits, name, indent_on));
                let tail_elem = self.core.side_range(|lits| {
                    write_indent(lits, indent_on, indent);
                    write_close_tag(lits, name, indent_on);
                });
                self.core.slots.elems.push((ph.id, indent + INDENT_WIDTH));
                if expand {
                    self.core.slots.expand.push((ph.id, 0));
                }
                self.core.ops.push(XOp::Body {
                    slot: ph.id,
                    optional: ph.optional,
                    dependent: false,
                    expand,
                    indent,
                    prefix,
                    tail_text,
                    tail_elem,
                });
            }
            // Windows writes `<X/>` for an element the BinXML closed as empty, and `<X></X>` for
            // one whose content is empty. Neither gets whitespace inside when indenting.
            ChildrenKind::Empty if element.self_closing => {
                self.core.lits.extend_from_slice(b"/>");
                self.newline();
            }
            ChildrenKind::Empty => {
                self.core.lits.push(b'>');
                self.close_tag_inline(element);
            }
            ChildrenKind::StaticInline => {
                self.core.lits.push(b'>');
                let nodes = &element.children;
                let mut idx = 0;
                while idx < nodes.len() {
                    self.core.check_size()?;
                    match &nodes[idx] {
                        // Mirror `render_nodes`' processing-instruction
                        // pairing: `<?target data?>` / `<?target?>`.
                        Node::PITarget(name) => {
                            if name.as_str().eq_ignore_ascii_case("xml") {
                                return Err(model_err(
                                    "a processing instruction named `xml`, which XML reserves",
                                ));
                            }
                            self.core.lits.extend_from_slice(b"<?");
                            self.core.lits.extend_from_slice(name.as_str().as_bytes());
                            if let Some(Node::PIData(data)) = nodes.get(idx + 1) {
                                self.core.lits.push(b' ');
                                let start = self.core.lits.len();
                                self.compile_raw_text(data);
                                // A `?>` in the data would end the instruction early.
                                let ends = |bytes: &[u8]| bytes.windows(2).position(|w| w == b"?>");
                                if ends(&self.core.lits[start..]).is_some() {
                                    let body = self.core.lits.split_off(start);
                                    let mut rest = &body[..];
                                    while let Some(at) = ends(rest) {
                                        self.core.lits.extend_from_slice(&rest[..=at]);
                                        self.core.lits.push(b' ');
                                        rest = &rest[at + 1..];
                                    }
                                    self.core.lits.extend_from_slice(rest);
                                }
                                self.core.lits.extend_from_slice(b"?>");
                                idx += 2;
                                continue;
                            }
                            self.core.lits.extend_from_slice(b"?>");
                        }
                        Node::PIData(_) => {
                            return Err(model_err("PIData without PITarget"));
                        }
                        node => self.compile_literal_content_node(node, false)?,
                    }
                    idx += 1;
                }
                self.close_tag_inline(element);
            }
            ChildrenKind::StaticLines => {
                // A materialized tree nests values' elements where they are used.
                if self.materialized && indent / INDENT_WIDTH >= MAX_RENDER_DEPTH {
                    return Err(nested_too_deeply());
                }
                self.core.lits.push(b'>');
                let open_end = self.core.lits.len();
                self.newline();
                return Ok(Some(OpenElement { open_end, left_out }));
            }
            ChildrenKind::Bail => {
                // Only placeholder-bearing shapes classify as Bail; on a
                // materialized tree that means an unresolved placeholder.
                return Err(if self.materialized {
                    unresolved_placeholder()
                } else {
                    bail_err()
                });
            }
        }
        Ok(None)
    }

    /// A child other than an element, on a line of its own.
    fn compile_line(&mut self, node: &Node<'a>, indent: u16) -> Result<()> {
        if let Node::Placeholder(ph) = node {
            if self.materialized {
                return Err(unresolved_placeholder());
            }
            self.core.check_size()?;
            self.core.flush_lit_run();
            let indent_on = self.indent_on;
            let ind = self
                .core
                .side_range(|lits| write_indent(lits, indent_on, indent));
            self.core.slots.elems.push((ph.id, indent));
            self.core.ops.push(XOp::ChildSlot {
                slot: ph.id,
                optional: ph.optional,
                indent,
                ind,
            });
        } else {
            self.core.check_size()?;
            self.indent_str(indent);
            self.compile_literal_content_node(node, false)?;
            self.newline();
        }
        Ok(())
    }

    /// Closes an element that `compile_start` left open.
    fn compile_end(&mut self, element: &Element<'_>, indent: u16, open: OpenElement) -> Result<()> {
        self.indent_str(indent);
        self.close_tag_inline(element);
        self.core.check_size()?;
        if let Some((at, start)) = open.left_out {
            self.core.flush_lit_run();
            let indent_on = self.indent_on;
            let empty = self.core.side_range(|lits| {
                lits.extend_from_within(start..open.open_end);
                write_close_tag(lits, element.name.as_str().as_bytes(), indent_on);
            });
            let deps = self.core.children_deps(self.arena, element);
            self.core.close_guard(at, |len, open| XOp::LeftOut {
                deps,
                len,
                empty,
                open,
            });
        }
        Ok(())
    }

    /// A child element. One that depends on a value (its DependencyId) compiles behind an
    /// `XOp::Depends`, which leaves it out when that value is NULL, as the tree walker does, or
    /// as a dependent `XOp::Body` when it holds that value.
    fn compile_child(&mut self, id: ElementId, indent: u16) -> Result<()> {
        match self.element_ref(id).dependency {
            Some(slot) if !self.materialized => {
                let at = self.core.open_guard();
                self.compile_element(id, indent)?;
                self.core.close_depends(at, slot);
                Ok(())
            }
            _ => self.compile_element(id, indent),
        }
    }

    fn close_tag_inline(&mut self, element: &Element<'_>) {
        write_close_tag(
            &mut self.core.lits,
            element.name.as_str().as_bytes(),
            self.indent_on,
        );
    }

    fn compile_attr(&mut self, attr: &Attr<'a>) -> Result<()> {
        if self.core.shared {
            self.core.budget.charge(attr.value.len());
        }
        // Placeholders are dynamic; everything else is compile-time constant.
        // Mirrors `attribute_value_is_empty` + `render_nodes`.
        let mut has_nonempty_const = false;
        let mut n_placeholders = 0usize;
        for node in attr.value.iter() {
            match node {
                Node::Placeholder(_) => {
                    if self.materialized {
                        return Err(model_err("unresolved placeholder in attribute value"));
                    }
                    n_placeholders += 1;
                }
                Node::Element(_) => {
                    return Err(element_in_attr());
                }
                Node::PITarget(_) | Node::PIData(_) => {
                    return Err(EvtxError::Unimplemented {
                        name: "processing instruction in attribute value".to_string(),
                    });
                }
                Node::Text(t) => {
                    if !t.is_empty() {
                        has_nonempty_const = true;
                    }
                }
                // `attribute_value_is_empty` treats CData (even zero-length)
                // as non-empty.
                Node::CData(_) | Node::EntityRef(_) | Node::CharRef(_) => has_nonempty_const = true,
                Node::Value(v) => {
                    if !crate::model::ir::is_optional_empty(v) {
                        has_nonempty_const = true;
                    }
                }
            }
        }

        if n_placeholders == 0 {
            if !has_nonempty_const {
                return Ok(()); // statically empty attribute: omitted
            }
            self.core.lits.push(b' ');
            self.core
                .lits
                .extend_from_slice(attr.name.as_str().as_bytes());
            self.core.lits.extend_from_slice(b"=\"");
            for node in attr.value.iter() {
                self.core.check_size()?;
                self.compile_literal_content_node(node, true)?;
            }
            self.core.lits.push(b'"');
            return Ok(());
        }

        if has_nonempty_const {
            // Attribute is always emitted; placeholders write inline.
            self.core.lits.push(b' ');
            self.core
                .lits
                .extend_from_slice(attr.name.as_str().as_bytes());
            self.core.lits.extend_from_slice(b"=\"");
            for node in attr.value.iter() {
                self.core.check_size()?;
                match node {
                    Node::Placeholder(ph) => {
                        self.core.flush_lit_run();
                        self.core.ops.push(XOp::Val {
                            slot: ph.id,
                            in_attr: true,
                        });
                    }
                    other => self.compile_literal_content_node(other, true)?,
                }
            }
            self.core.lits.push(b'"');
            return Ok(());
        }

        if n_placeholders > 1 {
            // Joint emptiness across several placeholders: not modeled.
            return Err(bail_err());
        }

        // Exactly one placeholder, no non-empty constants: conditional attr.
        // (Constant empty nodes contribute nothing in either branch.)
        let ph = attr
            .value
            .iter()
            .find_map(|n| match n {
                Node::Placeholder(ph) => Some(ph),
                _ => None,
            })
            .expect("counted placeholder");
        let name = attr.name.as_str().as_bytes();
        self.core.flush_lit_run();
        let pre = self.core.side_range(|lits| {
            lits.push(b' ');
            lits.extend_from_slice(name);
            lits.extend_from_slice(b"=\"");
        });
        self.core.ops.push(XOp::AttrVal { slot: ph.id, pre });
        Ok(())
    }

    /// Render one literal (placeholder-free) node into `lits`, mirroring
    /// `XmlEmitter::render_single_node`.
    fn compile_literal_content_node(&mut self, node: &Node<'a>, in_attribute: bool) -> Result<()> {
        match node {
            Node::Text(text) => self.compile_literal_text(text, in_attribute),
            Node::Value(value) => {
                let mut sink = std::mem::take(&mut self.core.lits);
                let res = self
                    .core
                    .vr
                    .write_xml_value_text(&mut sink, value, in_attribute);
                self.core.lits = sink;
                res
            }
            Node::EntityRef(name) => {
                // XML defines five entities, and a record can't declare another: a reference
                // to one is its text, `&name;`, as in JSON.
                let name = name.as_str();
                let defined = predefined_entity(name).is_some();
                self.core
                    .lits
                    .extend_from_slice(if defined { b"&" } else { b"&amp;" });
                self.core.lits.extend_from_slice(name.as_bytes());
                self.core.lits.push(b';');
                Ok(())
            }
            Node::CharRef(ch) => {
                // A reference to a character XML doesn't allow is no more allowed than the
                // character: `_`, as for one in text.
                match ch {
                    0x09 | 0x0A | 0x0D | 0x20..=0xD7FF | 0xE000..=0xFFFD => {
                        self.core
                            .lits
                            .extend_from_slice(format!("&#{};", ch).as_bytes());
                    }
                    _ => self.core.lits.push(b'_'),
                }
                Ok(())
            }
            Node::CData(text) => {
                if in_attribute {
                    self.compile_literal_text(text, true)
                } else {
                    let start = self.core.lits.len();
                    self.compile_raw_text(text);
                    let body = self.core.lits.split_off(start);
                    self.core.lits.extend_from_slice(b"<![CDATA[");
                    // A `]]>` in the text would end the section early: split it across two.
                    let mut rest = &body[..];
                    while let Some(at) = rest.windows(3).position(|w| w == b"]]>") {
                        self.core.lits.extend_from_slice(&rest[..at + 2]);
                        self.core.lits.extend_from_slice(b"]]><![CDATA[");
                        rest = &rest[at + 2..];
                    }
                    self.core.lits.extend_from_slice(rest);
                    self.core.lits.extend_from_slice(b"]]>");
                    Ok(())
                }
            }
            // PIs contribute nothing in content position (`render_single_node`).
            Node::PITarget(_) | Node::PIData(_) => Ok(()),
            Node::Element(_) => Err(element_in_text()),
            Node::Placeholder(_) => Err(unresolved_placeholder()),
        }
    }

    fn compile_literal_text(&mut self, text: &Text<'a>, in_attribute: bool) -> Result<()> {
        let mode = StringEscapeMode::Xml { in_attribute };
        match text {
            Text::Utf16(value) => {
                self.core
                    .vr
                    .write_utf16_escaped(&mut self.core.lits, *value, mode)
            }
            Text::Utf8(value) => self
                .core
                .vr
                .write_str_escaped(&mut self.core.lits, value, mode),
        }
    }

    /// Text as it is, for where XML has no escapes (a CDATA section, a processing
    /// instruction's data), but for the characters XML doesn't allow anywhere, which are `_`
    /// as in text (see `ValueRenderer::write_xml_escaped_str`). An unpaired surrogate is
    /// U+FFFD here, which XML allows, where text has `_` for it.
    fn compile_raw_text(&mut self, text: &Text<'a>) {
        /// How many bytes at `at` are a character XML doesn't allow: a C0 control other than
        /// tab, LF and CR, U+FFFE or U+FFFF.
        fn not_allowed(text: &[u8], at: usize) -> usize {
            match text[at] {
                b'\t' | b'\n' | b'\r' => 0,
                0x00..=0x1F => 1,
                0xEF if matches!(text.get(at + 1..at + 3), Some([0xBF, 0xBE | 0xBF])) => 3,
                _ => 0,
            }
        }
        let start = self.core.lits.len();
        self.write_raw_text(text);
        let written = &self.core.lits[start..];
        if (0..written.len()).all(|at| not_allowed(written, at) == 0) {
            return;
        }
        let written = self.core.lits.split_off(start);
        let mut at = 0;
        while at < written.len() {
            match not_allowed(&written, at) {
                0 => {
                    self.core.lits.push(written[at]);
                    at += 1;
                }
                len => {
                    self.core.lits.push(b'_');
                    at += len;
                }
            }
        }
    }

    fn write_raw_text(&mut self, text: &Text<'a>) {
        match text {
            Text::Utf16(value) => {
                let bytes = value.as_bytes();
                let units = bytes.len() / 2;
                if units > 0 {
                    let mut sink = std::mem::take(&mut self.core.lits);
                    let _ = utf16_simd::write_utf16le_raw(&mut sink, bytes, units);
                    self.core.lits = sink;
                }
            }
            Text::Utf8(value) => self.core.lits.extend_from_slice(value.as_bytes()),
        }
    }
}

enum ChildrenKind<'n> {
    /// No children (or only statically-empty literals): logically empty.
    Empty,
    /// Exactly one placeholder child (the `<Data>%1</Data>` shape).
    SinglePlaceholder(&'n Placeholder),
    /// All literal, no element children, at least one non-empty content node.
    StaticInline,
    /// Statically line-formed: literal elements (>=1 when placeholders are
    /// present), placeholders, and literal nodes each on their own line.
    StaticLines,
    Bail,
}

fn classify_children<'n>(element: &'n Element<'_>) -> ChildrenKind<'n> {
    if element.children.is_empty() {
        return ChildrenKind::Empty;
    }
    if element.children.len() == 1
        && let Node::Placeholder(ph) = &element.children[0]
    {
        return ChildrenKind::SinglePlaceholder(ph);
    }
    let mut has_placeholder = false;
    let mut has_literal_element = false;
    let mut has_literal_content = false;
    for node in &element.children {
        match node {
            Node::Placeholder(_) => has_placeholder = true,
            Node::Element(_) => has_literal_element = true,
            // PIs are neither content nor element (scan_class: Empty); they
            // render inline (paired) or as bare lines depending on layout.
            Node::PITarget(_) | Node::PIData(_) => {}
            Node::Text(t) | Node::CData(t) => {
                if !t.is_empty() {
                    has_literal_content = true;
                }
            }
            Node::EntityRef(_) | Node::CharRef(_) => has_literal_content = true,
            Node::Value(v) => {
                if !crate::model::ir::is_optional_empty(v) {
                    has_literal_content = true;
                }
            }
        }
    }
    if !has_placeholder {
        if has_literal_element {
            return ChildrenKind::StaticLines;
        }
        // Present-but-empty literal children are NOT logically empty
        // (`child_layout` counts Empty-class nodes as `any`): inline form.
        return ChildrenKind::StaticInline;
    }
    // Placeholders mixed with other children: the layout must be statically
    // line-formed, which requires a literal element child. Literal content
    // would render inline if no element materializes -> runtime layout fork.
    if has_literal_element && !has_literal_content {
        return ChildrenKind::StaticLines;
    }
    ChildrenKind::Bail
}

fn is_placeholder(node: &Node<'_>) -> bool {
    matches!(node, Node::Placeholder(_))
}

fn has_placeholder_attr(element: &Element<'_>) -> bool {
    element
        .attrs
        .iter()
        .any(|attr| attr.value.iter().any(is_placeholder))
}

/// Whether what `element` renders to varies by instance: it holds a placeholder, or an element
/// below it depends on a value.
fn subtree_varies(tree: &IrTree<'_>, element: &Element<'_>) -> bool {
    if has_placeholder_attr(element) {
        return true;
    }
    for node in &element.children {
        match node {
            Node::Placeholder(_) => return true,
            Node::Element(id) => {
                let child = tree.arena().get(*id).expect("element id");
                if child.dependency.is_some() || subtree_varies(tree, child) {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Per-record pre-flight (raw instance scan)
// ---------------------------------------------------------------------------

/// One raw substitution slot: a typed window into the chunk data.
#[derive(Clone, Copy)]
struct RawSlot {
    off: u32,
    len: u16,
    ty: u8,
    /// Index into `Preflight::nested` for single-instance BinXml slots;
    /// `u16::MAX` otherwise.
    nested: u16,
    /// Type-discriminated side-table index: `Preflight::ansi` for ANSI
    /// strings, `Preflight::arrays` for string arrays.
    aux: u32,
}

const NO_NESTED: u16 = u16::MAX;
const NO_AUX: u32 = u32::MAX;

impl RawSlot {
    /// The value's byte window in the chunk data.
    fn bytes<'d>(&self, data: &'d [u8]) -> &'d [u8] {
        &data[self.off as usize..self.off as usize + usize::from(self.len)]
    }

    /// Index into `Preflight::nested` for resolved nested instances.
    fn nested_idx(&self) -> Option<usize> {
        (self.nested != NO_NESTED).then_some(usize::from(self.nested))
    }

    /// Index into `Preflight::ansi` for pre-decoded ANSI payloads.
    fn ansi_idx(&self) -> Option<usize> {
        (self.ty == value_ty::ANSI_STRING && self.aux != NO_AUX).then_some(self.aux as usize)
    }

    /// A non-empty embedded BinXML value (renders as an element).
    fn is_binxml_payload(&self) -> bool {
        self.ty == value_ty::BIN_XML && self.len > 0
    }
}

/// A cached program and the substitution slots for one validated instance.
#[derive(Clone, Copy)]
pub(crate) struct Instance<S = SlotRange> {
    prog: usize,
    slots: S,
}

/// Reusable per-chunk pre-flight scratch.
#[derive(Default)]
struct Preflight<'a> {
    /// The initial descriptors of the preceding outer instance that need
    /// no payload checks or side tables. Their slots can be rebased.
    prefix: &'a [[u8; 4]],
    /// The descriptors of the record's outer instance.
    root: &'a [[u8; 4]],
    slots: Vec<RawSlot>,
    nested: Vec<Instance>,
    /// Decoded ANSI values, concatenated; `ansi_spans[i]` is value `i`.
    ansi: String,
    ansi_spans: Vec<(u32, u32)>,
    /// NUL-filter scratch for ANSI decoding, reset before every value.
    ansi_scratch: bumpalo::Bump,
    /// Per string-array slot: `(start, count)` into `array_items`.
    arrays: Vec<(u32, u32)>,
    /// Flat `(offset, byte len)` spans of string-array items (NUL-free).
    array_items: Vec<(u32, u16)>,
    /// The text of the chunk's recent UTF-16 values (see `text`).
    text: TextCache<'a>,
}

/// The `SlotTable::elems` index of the one place a nonempty BinXML value renders as
/// an element (`each_slot_once`). The event payload is usually the last
/// child, so search from that end. Bail for a stream the program never
/// renders, which must still be read, and for one that may build nothing,
/// which makes it NULL.
#[inline(never)]
fn element_index(
    stream: &[u8],
    slot: usize,
    elem_slots: &[(u16, u16)],
) -> std::result::Result<usize, PreflightBail> {
    if single_instance_offset(stream).is_none() && !starts_with_element(stream) {
        return Err(PreflightBail);
    }
    elem_slots
        .iter()
        .rposition(|&(rendered, _)| usize::from(rendered) == slot)
        .ok_or(PreflightBail)
}

/// How the pre-flight validates a descriptor of a given type.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TyClass {
    /// Arrays, exotics, unknowns: materialize lane.
    Reject,
    /// Exact wire width.
    Fixed(u8),
    /// Even-length UTF-16LE payload.
    Utf16,
    /// Any-length payload (NULL skips it, BINARY slices it).
    Sized,
    /// A BinXML stream of any length.
    BinXml,
    /// ANSI string: any length, pre-decoded at pre-flight.
    Ansi,
    /// Pointer-width integer: 4 (32-bit) or 8 (64-bit) bytes.
    SizeT,
    /// `8 + 4 * sub_authority_count` bytes.
    Sid,
    /// UTF-16 string array: even-length payload of NUL-terminated strings;
    /// admitted only on slots the program compiled as expandable.
    StrArray,
}

impl TyClass {
    /// The descriptor's width and type alone decide the scan's checks, and
    /// the slot it builds holds no side table entry or nested instance. Such
    /// a slot is the same for any payload and any program, so a later record
    /// with the same descriptor can reuse it at a new offset.
    /// SIDs read their payload, ANSI strings fill a side table, string arrays
    /// fill one and are checked against the program, and BinXML values are
    /// checked against the program and resolve nested instances.
    const fn checked_by_descriptor(self) -> bool {
        matches!(
            self,
            Self::Fixed(_) | Self::Utf16 | Self::Sized | Self::SizeT
        )
    }

    /// The preflight checked the value's width against its type (a SID's against its
    /// sub-authority count), and its text never needs escaping. A plan in `prefix` covers
    /// only such values, and NULLs.
    const fn plain_fixed_width(self) -> bool {
        matches!(self, Self::Fixed(_) | Self::SizeT | Self::Sid)
    }
}

/// The declarative wire-facts table the descriptor scan runs on.
const TY_CLASS: [TyClass; 256] = {
    use TyClass::*;
    use value_ty::*;
    let mut t = [Reject; 256];
    t[NULL as usize] = Sized;
    t[UTF16_STRING as usize] = Utf16;
    t[ANSI_STRING as usize] = Ansi;
    t[INT8 as usize] = Fixed(1);
    t[UINT8 as usize] = Fixed(1);
    t[INT16 as usize] = Fixed(2);
    t[UINT16 as usize] = Fixed(2);
    t[INT32 as usize] = Fixed(4);
    t[UINT32 as usize] = Fixed(4);
    t[INT64 as usize] = Fixed(8);
    t[UINT64 as usize] = Fixed(8);
    t[REAL32 as usize] = Fixed(4);
    t[REAL64 as usize] = Fixed(8);
    t[BOOL as usize] = Fixed(4); // a 4-byte i32 on the wire
    t[BINARY as usize] = Sized;
    t[GUID as usize] = Fixed(16);
    t[SIZE_T as usize] = SizeT;
    t[FILETIME as usize] = Fixed(8);
    t[SYSTIME as usize] = Fixed(16);
    t[SID as usize] = Sid;
    t[HEX_INT32 as usize] = Fixed(4);
    t[HEX_INT64 as usize] = Fixed(8);
    t[BIN_XML as usize] = BinXml;
    t[STR_ARRAY as usize] = StrArray;
    t
};

/// Fast-lane bail depth for nested instances (deeper chains use the slow
/// lane, which is itself capped — see `ir::MAX_BINXML_NESTING`).
const MAX_FAST_LANE_NESTING: usize = 8;

/// Sanity cap on a template instance's substitution count (the wire could
/// claim up to `u32::MAX`; nothing legitimate comes close).
pub(crate) const MAX_SUBSTITUTIONS: usize = 4096;

struct PreflightBail;

impl From<crate::err::DeserializationError> for PreflightBail {
    fn from(_: crate::err::DeserializationError) -> Self {
        PreflightBail
    }
}

impl From<EvtxError> for PreflightBail {
    fn from(_: EvtxError) -> Self {
        PreflightBail
    }
}

impl<'a> Preflight<'a> {
    fn ansi(&self, i: usize) -> &str {
        let (start, end) = self.ansi_spans[i];
        &self.ansi[start as usize..end as usize]
    }

    /// Start the outer instance. Logs often repeat the same descriptors up
    /// to the final BinXML value. Keep the prefix's slots (see
    /// `remember_prefix`) and point them at the new values. Nested instances
    /// append their own slots after these and never change the prefix.
    fn begin_record(&mut self, descriptors: &'a [[u8; 4]], off: &mut usize) {
        self.root = descriptors;
        self.nested.clear();
        self.ansi.clear();
        self.ansi_spans.clear();
        self.arrays.clear();
        self.array_items.clear();

        if !descriptors.starts_with(self.prefix) {
            self.prefix = &[];
        }
        self.slots.truncate(self.prefix.len());
        for slot in &mut self.slots {
            slot.off = *off as u32;
            *off += usize::from(slot.len);
        }
    }

    /// Remember the leading descriptors that are `checked_by_descriptor`,
    /// once every descriptor of the record passed. Their checks would pass
    /// again for the same descriptors, so the prefix stays valid even when
    /// this record later falls back for a nested instance or a constraint:
    /// those checks, and every slot after the prefix, run again each record.
    ///
    /// Only an outer instance that missed the prefix needs this second pass.
    /// Counting during validation would add work to every nested instance.
    fn remember_prefix(&mut self, descriptors: &'a [[u8; 4]]) {
        let count = self
            .slots
            .iter()
            .take_while(|s| TY_CLASS[usize::from(s.ty)].checked_by_descriptor())
            .count();
        self.prefix = &descriptors[..count];
    }

    /// Item spans of a string-array slot (validated by the pre-flight).
    fn str_array_items(&self, s: &RawSlot) -> &[(u32, u16)] {
        debug_assert_eq!(s.ty, value_ty::STR_ARRAY);
        let (start, count) = self.arrays[s.aux as usize];
        &self.array_items[start as usize..(start + count) as usize]
    }

    /// Emptiness of a slot, mirroring `is_optional_empty` over the value the
    /// regular path would have decoded (string NUL-truncation included).
    #[inline(always)]
    fn slot_empty(&self, s: &RawSlot, data: &[u8]) -> bool {
        match s.ty {
            value_ty::NULL => true,
            // The decoded string is empty when sized 0 or NUL-led (mirrors
            // `utf16_by_char_count` truncation).
            value_ty::UTF16_STRING => s.len == 0 || s.bytes(data).starts_with(&[0, 0]),
            value_ty::ANSI_STRING => s.ansi_idx().is_none_or(|i| self.ansi(i).is_empty()),
            value_ty::BINARY | value_ty::BIN_XML => s.len == 0,
            _ => false,
        }
    }

    /// Scan a `TemplateInstance` whose header starts at absolute `pos` (the
    /// byte after the 0x0c token). Appends slots/nested entries and returns
    /// `(instance, end_pos)`. Templates it parses charge the record's `budget`.
    #[allow(clippy::too_many_arguments)]
    fn scan_instance<P: StoredProgram>(
        &mut self,
        chunk: &'a EvtxChunk<'a>,
        pos: usize,
        depth: usize,
        mut cache: Option<&mut IrTemplateCache<'a>>,
        budget: &Budget,
        progs: &mut ProgramCache<P>,
        base_indent: u16,
        is_root: bool,
    ) -> std::result::Result<(Instance, usize), PreflightBail> {
        if depth > MAX_FAST_LANE_NESTING {
            return Err(PreflightBail);
        }
        let data = chunk.data;

        // Instance header (mirrors `read_template_values_cursor`).
        let mut cur = ByteCursor::with_pos(data, pos)?;
        let header = read_template_instance_header(&mut cur)?;
        let def_offset = header.def_offset;
        let n = header.num_substitutions as usize;
        if n > MAX_SUBSTITUTIONS {
            return Err(PreflightBail);
        }

        let key = (def_offset, base_indent, is_root);
        // Without a template cache the caller wants a speculative render.
        // Only use programs prepared by a previous fully decoded record.
        let prog = match cache.as_deref_mut() {
            Some(cache) => get_or_compile(chunk, key, progs, TemplateSource::Bytes(cache, budget)),
            None => progs.by_key.get(&key).copied().flatten(),
        }
        .ok_or(PreflightBail)?;

        // Descriptor table: n x (u16 size, u8 type, u8 pad), then the values.
        let table = cur.take_bytes(n * 4, "descriptor table")?;
        let descriptors = table.as_chunks::<4>().0;
        let mut off = cur.pos();
        let (slot_start, first) = if is_root {
            self.begin_record(descriptors, &mut off);
            // The matching prefix has the same widths, but the new record
            // can be closer to the end of the chunk.
            if off > data.len() {
                return Err(PreflightBail);
            }
            (0, self.slots.len())
        } else {
            (self.slots.len() as u32, 0)
        };
        // The `SlotTable::elems` entries that render nonempty BinXML values, in
        // program order. Empty until one is found; most records have one.
        let mut elements = usize::MAX..0;
        for (i, &[len_lo, len_hi, ty, _]) in descriptors.iter().enumerate().skip(first) {
            let len = u16::from_le_bytes([len_lo, len_hi]);
            let end = off + usize::from(len);
            if end > data.len() {
                return Err(PreflightBail);
            }
            let mut slot = RawSlot {
                off: off as u32,
                len,
                ty,
                nested: NO_NESTED,
                aux: NO_AUX,
            };
            match TY_CLASS[usize::from(ty)] {
                TyClass::Reject => return Err(PreflightBail),
                TyClass::Fixed(width) => {
                    if len != u16::from(width) {
                        return Err(PreflightBail);
                    }
                }
                TyClass::Utf16 => {
                    if len % 2 != 0 {
                        return Err(PreflightBail);
                    }
                }
                TyClass::SizeT => {
                    if !(len == 4 || len == 8) {
                        return Err(PreflightBail);
                    }
                }
                TyClass::Sid => {
                    // SID payload: revision, sub-authority count, 48-bit
                    // authority, then 4-byte sub-authorities.
                    let &[_revision, sub_count, ..] = &data[off..end] else {
                        return Err(PreflightBail);
                    };
                    if usize::from(len) != 8 + 4 * usize::from(sub_count) {
                        return Err(PreflightBail);
                    }
                }
                TyClass::StrArray => {
                    // Admitted only on slots the program compiled as
                    // expandable; everything else keeps the slow lane.
                    if len % 2 != 0 || !progs.programs[prog].slots().expands(i as u16) {
                        return Err(PreflightBail);
                    }

                    // Split the payload into NUL-terminated item spans now so the
                    // executor stays infallible. Mirrors the deserializer: every
                    // NUL ends an item; the payload must end exactly on one (the
                    // deserializer makes an item of an unterminated tail too, and
                    // its lane renders such a value).
                    let items_start = self.array_items.len() as u32;
                    let mut item_off = off;
                    for (pi, pair) in data[off..end].chunks_exact(2).enumerate() {
                        if let &[0, 0] = pair {
                            let nul_at = off + pi * 2;
                            self.array_items
                                .push((item_off as u32, (nul_at - item_off) as u16));
                            item_off = nul_at + 2;
                        }
                    }
                    let count = self.array_items.len() as u32 - items_start;
                    if item_off != end || count == 0 {
                        return Err(PreflightBail);
                    }
                    slot.aux = self.arrays.len() as u32;
                    self.arrays.push((items_start, count));
                }
                TyClass::BinXml if len > 0 => {
                    let index =
                        element_index(&data[off..end], i, progs.programs[prog].slots().elems())?;
                    elements.start = elements.start.min(index);
                    elements.end = elements.end.max(index + 1);
                }
                TyClass::Ansi if len > 0 => {
                    // Decode ANSI now so the executor stays infallible.
                    let codec = chunk.settings.get_ansi_codec();
                    self.ansi_scratch.reset();
                    let decoded = decode_ansi_value(codec, &data[off..end], &self.ansi_scratch)?;
                    slot.aux = self.ansi_spans.len() as u32;
                    let start = self.ansi.len() as u32;
                    self.ansi.push_str(&decoded);
                    self.ansi_spans.push((start, self.ansi.len() as u32));
                }
                TyClass::Sized | TyClass::Ansi | TyClass::BinXml => {}
            }
            self.slots.push(slot);
            off = end;
        }
        if is_root && first == 0 {
            self.remember_prefix(descriptors);
        }
        let slot_range = (slot_start, self.slots.len() as u32);

        // Resolve nested instances for slots this program renders as elements.
        // Recursive scans may append programs; keep indices, not a borrow of the cache.
        for element in elements {
            let (slot_id, child_indent) = progs.programs[prog].slots().elems()[element];
            if u32::from(slot_id) >= slot_range.1 - slot_range.0 {
                continue; // out-of-range -> Skip at exec
            }
            let idx = slot_start as usize + slot_id as usize;
            let s = self.slots[idx];
            if !s.is_binxml_payload() {
                continue;
            }
            let frag = s.bytes(data);
            let Some(inst_off) = single_instance_offset(frag) else {
                // Generic fragment: rendered via the materialized fallback
                // where the executor supports it; otherwise fall back.
                // Not one the executor may pass over: the stream would go unread, and a
                // record with a stream that can't be read fails.
                if cache.is_some()
                    && P::ALLOW_GENERIC_FRAGS
                    && !progs.programs[prog].slots().guards(slot_id)
                {
                    continue;
                }
                return Err(PreflightBail);
            };
            let (instance, nend) = self.scan_instance(
                chunk,
                s.off as usize + inst_off,
                depth + 1,
                cache.as_deref_mut(),
                budget,
                progs,
                child_indent,
                false,
            )?;
            // The nested instance must span its whole payload (allow EOF pad).
            if ends_stream(frag, nend - s.off as usize) != Some(true) {
                return Err(PreflightBail);
            }
            if self.nested.len() >= usize::from(u16::MAX) {
                return Err(PreflightBail);
            }
            self.slots[idx].nested = self.nested.len() as u16;
            self.nested.push(instance);
        }

        // Per-slot constraints (kept rare; violations route to the fallback).
        for c in progs.programs[prog].constraints() {
            if u32::from(c.slot()) >= slot_range.1 - slot_range.0 {
                continue; // out-of-range resolves to Skip everywhere
            }
            let s = &self.slots[slot_start as usize + c.slot() as usize];
            if c.violated(s.is_binxml_payload(), || self.slot_empty(s, data)) {
                return Err(PreflightBail);
            }
        }

        Ok((
            Instance {
                prog,
                slots: slot_range,
            },
            off,
        ))
    }
}

enum TemplateSource<'s, 'a> {
    /// The chunk's template, parsed into the cache at the record's expense.
    Bytes(&'s mut IrTemplateCache<'a>, &'s Budget),
    Validated(&'s IrTree<'a>, bool),
}

fn get_or_compile<'a, P: StoredProgram>(
    chunk: &'a EvtxChunk<'a>,
    key: (u32, u16, bool),
    progs: &mut ProgramCache<P>,
    source: TemplateSource<'_, 'a>,
) -> Option<usize> {
    let settings = &chunk.settings;
    let (def_offset, base_indent, is_root) = key;
    if let Some(entry) = progs.by_key.get(&key) {
        return *entry;
    }

    // Cross-chunk store, keyed by template content identity.
    let store = &*chunk.program_store;
    let store_key = store
        .key(chunk, def_offset)
        .map(|(template, names)| (template, names, base_indent, is_root));
    // Lock sections are bare map reads/inserts (compilation happens outside),
    // so a poisoned lock cannot hold inconsistent data: recover and continue.
    if let Some(sk) = store_key.as_ref()
        && let Some(entry) = P::shard(store)
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(sk)
    {
        return progs.insert(key, entry.clone());
    }
    // Every compilation gets a whole program's worth, so a failure is the template's own and
    // other chunks can skip it.
    if progs.budget < MAX_PROGRAM_SIZE {
        return progs.insert(key, None);
    }

    let budget = &mut progs.budget;
    let compiled = match source {
        TemplateSource::Validated(tree, has_literal_array) => P::compile(
            tree,
            has_literal_array,
            base_indent,
            is_root,
            settings,
            budget,
        )
        .map(Arc::new),
        TemplateSource::Bytes(cache, record) => cache
            .template_for_compile(chunk, def_offset, record)
            .ok()
            .and_then(|(tree, has_literal_array)| {
                P::compile(
                    tree,
                    has_literal_array,
                    base_indent,
                    is_root,
                    settings,
                    budget,
                )
                .map(Arc::new)
            }),
    };
    if let Some(sk) = store_key {
        let size = compiled.as_ref().map_or(0, |program| program.size());
        store.insert(P::shard(store), sk, compiled.clone(), size);
    }
    progs.insert(key, compiled)
}

// ---------------------------------------------------------------------------
// Per-record entry + executor
// ---------------------------------------------------------------------------

/// The two raw renderers reuse this scratch for one chunk. Values and
/// descriptors may borrow that chunk, never a previous chunk.
#[derive(Default)]
pub(crate) struct CompiledRenderer<'a> {
    preflight: Preflight<'a>,
    values: ValueRenderer,
}

/// Try to render one record's BinXML via the compiled-template path, within `budget`.
///
/// The chunk API supplies the template cache. The record API passes `None`
/// to use only programs that it already prepared by decoding another record.
/// In that mode nothing compiles and no fragment is built, so the render
/// builds no tree and changes no cache. It spends none of `budget`'s nodes,
/// except that a separate-attributes program charges for the tree it replaces
/// (see `JsonProgram::clone_cost`), as the decoder's render would. A miss,
/// rolled back or not, leaves the record's whole budget to the normal decoder.
///
/// Returns `Ok(false)` with `out` untouched when the record isn't covered (the
/// caller then uses the regular path). On `Ok(true)` the record was rendered
/// byte-identically to `P::render_tree` over the materialized record, with
/// `mta::add_rendering_info` applied when an `.MTA` file is set, except that only
/// the walkers count the nodes they visit (see `MAX_RENDER_NODES`): a record that
/// visits too many there can render here. A record that renders past
/// `MAX_RECORD_OUTPUT` fails here, as it would there, and leaves its partial
/// output in `out`.
pub(crate) fn try_render_compiled<'a, P: StoredProgram>(
    raw: &RawRecord<'_>,
    chunk: &'a EvtxChunk<'a>,
    cache: Option<&mut IrTemplateCache<'a>>,
    progs: &mut ProgramCache<P>,
    renderer: &mut CompiledRenderer<'a>,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let rendered = render_compiled(raw, chunk, cache, progs, renderer, budget, out);
    // A record that this lane didn't render leaves no plan for the next.
    if !matches!(rendered, Ok(true)) {
        progs.plan.get_mut().clear();
    }
    rendered
}

/// `try_render_compiled`, which drops the program cache's plan unless this renders the record.
fn render_compiled<'a, P: StoredProgram>(
    raw: &RawRecord<'_>,
    chunk: &'a EvtxChunk<'a>,
    mut cache: Option<&mut IrTemplateCache<'a>>,
    progs: &mut ProgramCache<P>,
    renderer: &mut CompiledRenderer<'a>,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let CompiledRenderer {
        preflight: pf,
        values: vr,
    } = renderer;
    let bytes = raw.bytes;
    // Single-instance stream shape (mirrors `read_single_instance_stream`).
    let Some(inst_off) = single_instance_offset(bytes) else {
        return Ok(false);
    };
    let Ok(stream_offset) = binxml_slice_offset_in(chunk.data, bytes) else {
        return Ok(false);
    };
    let stream_offset = stream_offset as usize;
    let Ok((instance, end)) = pf.scan_instance(
        chunk,
        stream_offset + inst_off,
        0,
        cache.as_deref_mut(),
        budget,
        progs,
        0,
        true,
    ) else {
        return Ok(false);
    };
    // Anything after the instance other than EOF is unhandled here, and so
    // is an instance that read past the record (the regular path accepts it).
    if ends_stream(bytes, end - stream_offset) != Some(true) {
        return Ok(false);
    }
    let values = RawValues {
        pf,
        data: chunk.data,
        budget: budget.clone(),
        plan: &progs.plan,
        recording: Cell::new(false),
    };
    let rendering_info = match chunk.settings.get_mta() {
        None => None,
        Some(mta) => {
            let Some(fields) = progs.programs[instance.prog].system_fields() else {
                return Ok(false);
            };
            let slots = values.slots(instance.slots);
            let value = |id| values.mta_value(slots, id, progs, chunk);
            if fields.needs_tree(value) {
                return Ok(false);
            }
            fields.rendering_info(mta, raw.event_record_id, value)
        }
    };
    let speculative = cache.is_none();
    if speculative {
        // The record API renders each record into a buffer of its own.
        // Reserve it only now that the preflight accepted the record, so a
        // miss there allocates nothing. The executor can still roll back
        // after this, and then the space goes unused. A referenced template
        // can fill four times the input size with markup. Cap that extra
        // space at 1 KiB so large payloads don't pay the multiplier.
        out.reserve((4 * bytes.len()).min(bytes.len() + 1024));
    }
    let start = out.len();
    let program = instance.prog;
    let rendered = exec_or_rollback(instance, progs, &values, chunk, cache, vr, out);
    // Fragments are built only with a template cache, so without one only a
    // separate-attributes program spends nodes, which a rollback refunded.
    debug_assert!(
        !speculative
            || progs.programs[program].separate_attributes()
            || values.budget.nodes.get() == budget.nodes.get()
    );
    budget.nodes.set(values.budget.nodes.get());
    if !rendered? {
        return Ok(false);
    }
    if let Some(info) = rendering_info {
        // With an MTA file, separate attributes always use the tree walker.
        debug_assert!(!progs.programs[program].separate_attributes());
        let appended = append_rendering_info::<P>(&info, chunk, start, out);
        values.budget().check(out.len())?;
        if !appended {
            out.truncate(start);
            return Ok(false);
        }
        #[cfg(test)]
        MTA_SPLICES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(true)
}

/// How many records got their `RenderingInfo` from `try_render_compiled`, for the tests in
/// `mta` that check it renders them as the record's tree does.
#[cfg(test)]
pub(crate) static MTA_SPLICES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Adds `info` to the record rendered at `out[start..]`, where `mta::add_rendering_info` puts
/// it in a record's tree.
fn append_rendering_info<'a, P: StoredProgram>(
    info: &RenderingInfo<'a>,
    chunk: &'a EvtxChunk<'a>,
    start: usize,
    out: &mut Vec<u8>,
) -> bool {
    let bump = &chunk.arena;
    let mut arena = IrArena::new_in(bump);
    let root = mta::rendering_info_element(info, &mut arena, bump);
    P::append_to_event(&IrTree::new(arena, root), &chunk.settings, start, out)
}

/// `P::exec`, truncating `out` back unless it renders. `Ok(false)` on an error, for the
/// caller to render the record's tree, which fails the same way: errors are unreachable after
/// a successful preflight except for attribute-position BinXml elements, which the regular
/// path also rejects per record, and the caps of the fragments it walks (see `Budget`).
/// Output past `MAX_RECORD_OUTPUT` fails the record here, without rendering it again, and
/// stays in `out` for `ChunkBudget::render` to charge.
fn exec_or_rollback<'a, P: TemplateProgram, V: ValueSource<'a>>(
    instance: Instance<V::Scope>,
    progs: &ProgramCache<P>,
    values: &V,
    chunk: &'a EvtxChunk<'a>,
    cache: Option<&mut IrTemplateCache<'a>>,
    vr: &mut ValueRenderer,
    out: &mut Vec<u8>,
) -> Result<bool> {
    let start = out.len();
    let nodes = values.budget().nodes.get();
    let ok = P::exec(instance, progs, values, chunk, cache, vr, out).is_ok();
    values.budget().check(out.len())?;
    if !ok {
        out.truncate(start);
        // The fallback builds the tree that a separate-attributes program charged for, and
        // pays for it then. Those programs build nothing, so this refunds only that charge.
        if progs.programs[instance.prog].separate_attributes() {
            values.budget().nodes.set(nodes);
        }
    }
    Ok(ok)
}

/// Runtime slot class for `Body`/`ChildSlot` branching.
enum SlotClass {
    /// NULL, for an element that depends on its value: the element is left out.
    LeftOut,
    Skip,
    TextLike,
    Element,
}

fn exec<'a, V: ValueSource<'a>>(
    instance: Instance<V::Scope>,
    progs: &XmlProgramCache,
    pf: &V,
    chunk: &'a EvtxChunk<'a>,
    mut cache: Option<&mut IrTemplateCache<'a>>,
    vr: &mut ValueRenderer,
    out: &mut Vec<u8>,
) -> Result<()> {
    let prog = &progs.programs[instance.prog];
    let lits = &prog.lits;
    let slots = pf.slots(instance.slots);
    let slot_at = |id: u16| slots.get(usize::from(id));
    let classify = |slot: u16, optional: bool, dependent: bool| -> SlotClass {
        match slot_at(slot) {
            None => SlotClass::Skip,
            Some(s) => {
                if pf.empty(s) {
                    if dependent && pf.null(s) {
                        SlotClass::LeftOut
                    } else if optional {
                        SlotClass::Skip
                    } else {
                        SlotClass::TextLike
                    }
                } else if pf.element(s) {
                    SlotClass::Element
                } else {
                    SlotClass::TextLike
                }
            }
        }
    };

    macro_rules! write_val {
        ($s:expr, $in_attr:expr) => {{
            let s = $s;
            pf.write(
                s,
                vr,
                out,
                StringEscapeMode::Xml {
                    in_attribute: $in_attr,
                },
            )?;
        }};
    }

    let null = |slot: u16| slot_at(slot).is_some_and(|s| pf.null(s));
    let replayed = pf.replay_prefix(instance, vr, out)?;
    let mut ops = prog.ops.get(replayed..).ok_or_else(prefix::stale)?.iter();
    while let Some(op) = ops.next() {
        match op {
            XOp::Lit(r) => r.write(lits, out),
            XOp::Depends { slot, len, open } => {
                if null(*slot) {
                    skip(&mut ops, *len);
                } else {
                    open.write(lits, out);
                }
            }
            XOp::LeftOut {
                deps,
                len,
                empty,
                open,
            } => {
                if (deps.of(prog.slots.deps()).iter()).all(|&(slot, _)| null(slot)) {
                    empty.write(lits, out);
                    skip(&mut ops, *len);
                } else {
                    open.write(lits, out);
                }
            }
            XOp::Val { slot, in_attr } => {
                if let Some(s) = slot_at(*slot) {
                    if pf.element(s) {
                        return Err(element_in_attr());
                    }
                    write_val!(s, *in_attr);
                }
            }
            XOp::AttrVal { slot, pre } => {
                if let Some(s) = slot_at(*slot)
                    && !pf.empty(s)
                {
                    if pf.element(s) {
                        return Err(element_in_attr());
                    }
                    pre.write(lits, out);
                    write_val!(s, true);
                    out.push(b'"');
                }
            }
            XOp::Body {
                slot,
                optional,
                dependent,
                expand,
                indent,
                prefix,
                tail_text,
                tail_elem,
            } => {
                // An array isn't NULL, so it is never left out.
                if *expand && let Some(items) = slot_at(*slot).and_then(|s| pf.array(s)) {
                    // Array: the element repeats per item.
                    for item in items {
                        // Each item repeats the element's indentation.
                        pf.budget().check(out.len())?;
                        prefix.write(lits, out);
                        vr.write_value_text(
                            out,
                            &BinXmlValue::StringType(item),
                            StringEscapeMode::Xml {
                                in_attribute: false,
                            },
                        )?;
                        tail_text.write(lits, out);
                    }
                } else {
                    match classify(*slot, *optional, *dependent) {
                        SlotClass::LeftOut => {}
                        SlotClass::Skip => {
                            prefix.write(lits, out);
                            tail_text.write(lits, out);
                        }
                        SlotClass::TextLike => {
                            prefix.write(lits, out);
                            if let Some(s) = slot_at(*slot) {
                                write_val!(s, false);
                            }
                            tail_text.write(lits, out);
                        }
                        SlotClass::Element => {
                            pf.reached_payload(prog.ops.len() - ops.len() - 1, out);
                            prefix.write(lits, out);
                            let s = slot_at(*slot).expect("element class implies present");
                            if prog.indent_on {
                                out.push(b'\n');
                            }
                            render_element_slot(
                                s,
                                progs,
                                pf,
                                chunk,
                                cache.as_deref_mut(),
                                vr,
                                *indent + INDENT_WIDTH,
                                prog.indent_on,
                                out,
                            )?;
                            tail_elem.write(lits, out);
                        }
                    }
                }
            }
            XOp::ChildSlot {
                slot,
                optional,
                indent,
                ind,
            } => match classify(*slot, *optional, false) {
                SlotClass::LeftOut | SlotClass::Skip => {}
                SlotClass::TextLike => {
                    ind.write(lits, out);
                    if let Some(s) = slot_at(*slot) {
                        write_val!(s, false);
                    }
                    if prog.indent_on {
                        out.push(b'\n');
                    }
                }
                SlotClass::Element => {
                    pf.reached_payload(prog.ops.len() - ops.len() - 1, out);
                    let s = slot_at(*slot).expect("element class implies present");
                    render_element_slot(
                        s,
                        progs,
                        pf,
                        chunk,
                        cache.as_deref_mut(),
                        vr,
                        *indent,
                        prog.indent_on,
                        out,
                    )?;
                }
            },
        }
    }
    Ok(())
}

/// Render an element-class slot: a nested compiled instance, or a generic
/// BinXml fragment via the materialized fallback renderer.
#[allow(clippy::too_many_arguments)]
fn render_element_slot<'a, V: ValueSource<'a>>(
    s: &V::Value,
    progs: &XmlProgramCache,
    pf: &V,
    chunk: &'a EvtxChunk<'a>,
    cache: Option<&mut IrTemplateCache<'a>>,
    vr: &mut ValueRenderer,
    indent: u16,
    indent_on: bool,
    out: &mut Vec<u8>,
) -> Result<()> {
    if let Some(inst) = pf.nested(s) {
        // Instances can share a program.
        pf.budget().check(out.len())?;
        return exec(inst, progs, pf, chunk, cache, vr, out);
    }
    if let Some((arena, roots)) = pf.fragment(s) {
        return render_fragment_roots_xml(arena, roots, indent, indent_on, pf.budget(), out);
    }
    // Generic (non-instance) fragment: materialize and render. Cold path.
    let Some(cache) = cache else {
        return Err(unresolved_placeholder());
    };
    let frag = pf.bytes(s).ok_or_else(unresolved_placeholder)?;
    let (arena, roots) = build_fragment_from_binxml_bytes(frag, chunk, cache, pf.budget())?;
    render_fragment_xml(&arena, roots, indent, indent_on, pf.budget(), out)
}

// ---------------------------------------------------------------------------
// JSON programs
// ---------------------------------------------------------------------------

/// One attribute member inside a `JOp::Elem` `#attributes` object.
#[derive(Debug, Clone, Copy)]
enum JAttrPart {
    /// Pre-rendered `"name":value` member; always emitted.
    Literal(LitRange),
    /// Conditional member: `"name":` key bytes plus the value from `slot`,
    /// omitted when the slot is empty.
    Placeholder { key: LitRange, slot: u16 },
}

#[derive(Debug, Clone, Copy)]
enum JOp {
    /// Emit `lits[range]`.
    Lit(LitRange),
    /// As `XOp::Depends`: `open` and the next `len` ops write an object member whose element
    /// depends on `slot`, and are skipped when that value is NULL.
    Depends { slot: u16, len: u32, open: LitRange },
    /// As `XOp::LeftOut`: when every value of `deps` is NULL, write `empty` (`null`, the value
    /// of an element left without children) instead of `open` and the next `len` ops.
    LeftOut {
        deps: LitRange,
        len: u32,
        empty: LitRange,
        open: LitRange,
    },
    /// The comma before an object member when the members before it may all have been left
    /// out: none when the object is still empty.
    Comma,
    /// A leaf element value: `null`/`""` when empty, bare number for
    /// int/bool-typed slots, nested-instance object for BinXml slots,
    /// quoted escaped string otherwise.
    LeafVal {
        prefix: LitRange,
        slot: u16,
        empty: LitRange,
        /// As `XOp::Body`'s.
        dependent: bool,
    },
    /// `write_element_value` for an element with placeholder attributes and
    /// at most one placeholder content child (no element children possible).
    /// In separate mode, the whole member as `member_key_plain` writes it: the
    /// attributes' member when it has one, then the value's unless only the
    /// attributes have something to write.
    Elem {
        /// A range of the program's `parts`.
        attrs: LitRange,
        content: Option<u16>,
        /// In separate mode the member's key without its closing quote (see
        /// `write_member_stem`). Empty otherwise, for the `#attributes` form.
        key: LitRange,
    },
    /// A placeholder in element-child position inside an object: emits
    /// `,"<NestedRootName>[_N]": { ... }` when the slot is a nested instance,
    /// nothing when empty. Pre-flight guarantees elem-or-empty.
    SlotChild {
        slot: u16,
        /// The names of the preceding static members in `lits`, each after its length
        /// in four bytes. Each is there once, so a nested root that has one of them is numbered
        /// `_1`.
        static_names: LitRange,
        /// Whether any object member unconditionally precedes this op.
        lead_comma: bool,
    },
}

impl JOp {
    /// The slots this op renders, each as often as it uses it. `parts` are the program's.
    fn slots(&self, parts: &[JAttrPart]) -> impl Iterator<Item = u16> {
        let (attrs, slot) = match self {
            JOp::Lit(_) | JOp::Depends { .. } | JOp::LeftOut { .. } | JOp::Comma => (None, None),
            JOp::LeafVal { slot, .. } | JOp::SlotChild { slot, .. } => (None, Some(*slot)),
            JOp::Elem { attrs, content, .. } => (Some(attrs.of(parts)), *content),
        };
        let attrs = attrs.into_iter().flatten().filter_map(|part| match part {
            JAttrPart::Placeholder { slot, .. } => Some(*slot),
            JAttrPart::Literal(_) => None,
        });
        attrs.chain(slot)
    }
}

impl CompiledOp for JOp {
    fn buffers() -> &'static LocalKey<Cell<Buffers<Self>>> {
        &JSON_BUFFERS
    }

    fn lit(r: LitRange) -> Self {
        JOp::Lit(r)
    }

    fn as_lit(&self) -> Option<LitRange> {
        match self {
            JOp::Lit(r) => Some(*r),
            _ => None,
        }
    }

    fn depends(slot: u16, len: u32, open: LitRange) -> Self {
        JOp::Depends { slot, len, open }
    }

    fn depend_on(&mut self, dependency: u16) -> bool {
        match self {
            JOp::LeafVal {
                slot, dependent, ..
            } if *slot == dependency => {
                *dependent = true;
                true
            }
            _ => false,
        }
    }
}

/// A compiled JSON template program.
pub(crate) struct JsonProgram {
    /// What running the program charges the record's nodes (see [`MAX_RENDER_NODES`]). In
    /// separate-attributes mode, where these programs replace building the record's tree,
    /// they charge what building it does (`materialize_instance`), so that a record fails or
    /// renders as it did there: the template's nodes, and one more for placing a nested root
    /// (`separate_clone_cost`). A template has at least its root, so this is zero only in the
    /// default format, where programs charge nothing.
    clone_cost: usize,
    lits: Vec<u8>,
    ops: Vec<JOp>,
    /// The attributes of `JOp::Elem` ops.
    parts: Vec<JAttrPart>,
    /// It expands the slots whose `LeafVal` sits at a positional-`Data` aggregation site
    /// (string arrays allowed: they render as a JSON array `#text`).
    slots: SlotTable,
    /// Raw root element name bytes in `lits` (member key for nested-instance values).
    root_name: LitRange,
    system_fields: Option<SystemFields>,
}

impl TemplateProgram for JsonProgram {
    const ALLOW_GENERIC_FRAGS: bool = false;
    fn separate_attributes(&self) -> bool {
        self.clone_cost != 0
    }
    #[inline(always)]
    fn slots(&self) -> &SlotTable {
        &self.slots
    }
    #[inline(always)]
    fn constraints(&self) -> impl Iterator<Item = SlotConstraint> {
        self.slots.constraints()
    }
    fn root_name(&self) -> &[u8] {
        self.root_name.of(&self.lits)
    }
    fn system_fields(&self) -> Option<&SystemFields> {
        self.system_fields.as_ref()
    }
    fn compile(
        tree: &IrTree<'_>,
        has_literal_array: bool,
        _base_indent: u16,
        is_root: bool,
        settings: &ParserSettings,
        budget: &mut usize,
    ) -> Option<Self> {
        compile_json_template(tree, has_literal_array, is_root, settings, budget)
    }
    fn size(&self) -> usize {
        std::mem::size_of::<Self>()
            + heap_size(&self.lits)
            + heap_size(&self.ops)
            + heap_size(&self.parts)
            + self.slots.heap_size()
            + (self.system_fields.as_ref()).map_or(0, SystemFields::heap_size)
    }
    fn exec<'a, V: ValueSource<'a>>(
        instance: Instance<V::Scope>,
        progs: &ProgramCache<Self>,
        values: &V,
        _chunk: &'a EvtxChunk<'a>,
        _cache: Option<&mut IrTemplateCache<'a>>,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        exec_json(instance, progs, values, vr, out)
    }
    /// The single-walker slow lane, honoring `--separate-json-attributes`.
    fn render_tree(
        tree: &IrTree<'_>,
        settings: &ParserSettings,
        budget: &Budget,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let mut c = JsonCompiler::new(
            Some(tree),
            std::mem::take(out),
            settings.should_separate_json_attributes(),
            budget.clone(),
            tree.arena().bump(),
        );
        let res = c.render_root_plain();
        debug_assert!(c.core.ops.is_empty(), "materialized walk produced ops");
        debug_assert!(res.is_err() || c.keys.all_closed());
        budget.nodes.set(c.core.budget.nodes.get());
        *out = c.core.lits;
        res
    }
}

/// What the members of a JSON object written so far say about the next one's comma.
#[derive(Default)]
struct Members {
    /// A member that is written whatever the instance.
    certain: bool,
    /// A member that an instance can leave out.
    possible: bool,
}

struct JsonCompiler<'t, 'a> {
    tree: Option<&'t IrTree<'a>>,
    core: CompilerCore<JOp>,
    /// Emit attribute objects as siblings of the corresponding member.
    separate: bool,
    /// Whether to number the `Data` names that repeat in a container, and put runs of one in an
    /// array: when compiling, and for trees whose names may repeat.
    data_names: bool,
    /// Elements open in the materialized walk (see [`MAX_RENDER_DEPTH`]).
    depth: u16,
    /// The keys of the innermost open object.
    keys: Keys<'t>,
}

impl<'t, 'a> JsonCompiler<'t, 'a> {
    /// `bump` holds the names of the objects' members while the compiler lives.
    fn new(
        tree: Option<&'t IrTree<'a>>,
        lits: Vec<u8>,
        separate: bool,
        budget: Budget,
        bump: &'t Bump,
    ) -> Self {
        let shared = tree.is_some_and(|tree| tree.arena().shared());
        JsonCompiler {
            tree,
            core: CompilerCore::new(lits, budget, shared),
            separate,
            data_names: tree.is_some_and(|tree| tree.arena().repeated_names()),
            depth: 0,
            keys: Keys::new_in(bump),
        }
    }
}

fn compile_json_template(
    tree: &IrTree<'_>,
    has_literal_array: bool,
    is_root: bool,
    settings: &ParserSettings,
    budget: &mut usize,
) -> Option<JsonProgram> {
    if has_literal_array {
        return None;
    }
    let separate = settings.should_separate_json_attributes();
    let clone_cost = if separate {
        separate_clone_cost(tree, is_root, settings)?
    } else {
        0
    };
    let root = tree.root_element();
    let root_container = is_data_container_name(root.name.as_str());
    let mut c = JsonCompiler::new(
        Some(tree),
        Vec::new(),
        separate,
        Budget::program(),
        tree.arena().bump(),
    );
    c.core.start();
    // Template stats aren't at hand, and compiling happens once.
    c.data_names = true;
    let compiled = (|| {
        if is_root {
            c.core.lits.push(b'{');
            c.root_key_plain(root).map_err(|_| Bail)?;
        }
        c.compile_element_value(tree.root(), root_container)?;
        // A dependency must never skip the nested instance whose nodes we
        // charge. Permit just one direct child of the outer root.
        if separate && !c.core.slots.elems.is_empty() {
            let &[(slot, _)] = c.core.slots.elems.as_slice() else {
                return Err(Bail);
            };
            if !is_root
                || !root
                    .children
                    .iter()
                    .any(|n| matches!(n, Node::Placeholder(ph) if ph.id == slot))
            {
                return Err(Bail);
            }
        }
        Ok(())
    })();
    debug_assert!(compiled.is_err() || c.keys.all_closed());
    let written = c.core.lits.len() + std::mem::size_of_val(c.core.ops.as_slice());
    let program = match compiled {
        Ok(())
            if c.core.check_size().is_ok()
                && each_slot_once(
                    &mut c.core.used,
                    c.core.ops.iter().flat_map(|op| op.slots(&c.core.parts)),
                ) =>
        {
            if is_root {
                c.core.lits.push(b'}');
            }
            let root_name = c.core.root_name(root);
            // As `compile_xml_template`: no spare capacity.
            Some(JsonProgram {
                clone_cost,
                lits: c.core.lits.to_vec(),
                ops: c.core.ops.to_vec(),
                parts: c.core.parts.to_vec(),
                slots: c.core.slots.to_table(),
                root_name,
                system_fields: settings.get_mta().and_then(|_| SystemFields::of(tree)),
            })
        }
        _ => None,
    };
    c.core.end();
    *budget = budget.saturating_sub(program.as_ref().map_or(written, JsonProgram::size));
    program
}

/// Return the node count the tree builder would charge for a template.
/// Leave layouts where the count could vary to the tree builder.
fn separate_clone_cost(
    tree: &IrTree<'_>,
    is_root: bool,
    settings: &ParserSettings,
) -> Option<usize> {
    let root = tree.root_element();
    let declines = settings.record_needs_tree()
        // Bound the combined depth of the outer and nested templates.
        || tree.arena().count() > MAX_ELEMENT_DEPTH / 2
        // The tree walker never flattens `Data` at the outer root.
        || (is_root && is_data_container_name(root.name.as_str()))
        || has_placeholder_attr(root)
        // The parent's `JOp::SlotChild` writes a nested root's key, and no attributes member.
        || (!is_root
            && (!root.attrs.is_empty() || ends_as_a_made_key(root.name.as_str().as_bytes())));
    if declines {
        return None;
    }
    // Placing a nested root in its parent costs one more (`resolve_placeholder_into`).
    let nodes = TemplateStats::simple_clone_cost(tree)? + usize::from(!is_root);
    // The outer and the nested charge then fit one record's budget together.
    (nodes <= MAX_RENDER_NODES / 2).then_some(nodes)
}

/// Whether `name` ends as a numbered key does, in `_` and digits.
fn ends_in_a_number(name: &[u8]) -> bool {
    let digits = name.iter().rev().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && name.len() > digits && name[name.len() - digits - 1] == b'_'
}

fn is_data_container_name(name: &str) -> bool {
    name == "EventData" || name == "UserData"
}

fn is_data_element_name(name: &str) -> bool {
    name == "Data"
}

/// Compile-time emptiness of a literal (placeholder-free) node, mirroring
/// `scan_class` Content-detection for literals.
fn literal_nonempty(node: &Node<'_>) -> bool {
    match node {
        Node::Text(t) | Node::CData(t) => !t.is_empty(),
        Node::EntityRef(_) | Node::CharRef(_) => true,
        Node::Value(v) => !crate::model::ir::is_optional_empty(v),
        Node::Element(_) | Node::Placeholder(_) | Node::PITarget(_) | Node::PIData(_) => false,
    }
}

impl<'t, 'a> JsonCompiler<'t, 'a> {
    fn tree(&self) -> &'t IrTree<'a> {
        self.tree.expect("tree-bound walk")
    }

    /// `write_element_value` equivalent: emits the VALUE of `element` (the
    /// member key is the caller's responsibility).
    fn compile_element_value(
        &mut self,
        id: ElementId,
        container: bool,
    ) -> std::result::Result<(), Bail> {
        let element = self.element_ref(id);

        // Placeholder-free subtree: render via the materialized layer (the
        // same implementation the slow lane uses).
        if !subtree_varies(self.tree(), element) {
            return self
                .write_element_value_with(element, container, self.separate, false)
                .map_err(|_| Bail);
        }

        let ph_attrs = has_placeholder_attr(element);
        let static_attr_text = element
            .attrs
            .iter()
            .any(|a| !a.value.iter().any(is_placeholder) && a.value.iter().any(literal_nonempty));

        match classify_children(element) {
            ChildrenKind::SinglePlaceholder(ph) => {
                // In separate mode the caller writes the attributes apart.
                if self.separate || (!ph_attrs && !static_attr_text) {
                    // Leaf shape: `null` when empty, primitive otherwise.
                    self.compile_leaf_val(ph.id, b"null", container)
                } else {
                    self.compile_elem_op(element, Some(ph.id), None)
                }
            }
            ChildrenKind::Empty => {
                if !ph_attrs || self.separate {
                    // Statically resolvable: `null` or attrs-only object.
                    // (subtree_varies was true, so this can't happen.) In separate mode
                    // `compile_separate_member` takes these.
                    Err(Bail)
                } else {
                    self.compile_elem_op(element, None, None)
                }
            }
            ChildrenKind::StaticInline => Err(Bail), // literal text + ph attrs: rare
            ChildrenKind::StaticLines => self.compile_object_body(element, container, ph_attrs),
            ChildrenKind::Bail => Err(Bail),
        }
    }

    // Fuse the literal prefix with its value to avoid a second dispatch per field.
    fn push_leaf_val(&mut self, slot: u16, empty: LitRange) {
        let prefix = if let Some(JOp::Lit(prefix)) = self.core.ops.last() {
            let prefix = *prefix;
            self.core.ops.pop();
            prefix
        } else {
            LitRange(0, 0)
        };
        self.core.ops.push(JOp::LeafVal {
            prefix,
            slot,
            empty,
            dependent: false,
        });
    }

    /// Compile a member with attributes in separate mode: its attributes' member, then its
    /// value's, which the tree walker leaves out when the attributes have one and the element
    /// has no content (`member_key_plain`). A leaf or empty element decides that per instance,
    /// in `JOp::Elem`. Any other must decide it here: literal attributes, and an element child
    /// that no dependency can leave out.
    fn compile_separate_member(
        &mut self,
        id: ElementId,
        suffix: u32,
    ) -> std::result::Result<(), Bail> {
        let child = self.element_ref(id);
        if subtree_varies(self.tree(), child) {
            match classify_children(child) {
                ChildrenKind::SinglePlaceholder(ph) => {
                    return self.compile_elem_op(child, Some(ph.id), Some(suffix));
                }
                ChildrenKind::Empty => return self.compile_elem_op(child, None, Some(suffix)),
                ChildrenKind::StaticLines
                    if child.children.iter().any(|node| {
                        matches!(node, Node::Element(id)
                            if self.element_ref(*id).dependency.is_none())
                    }) && !has_placeholder_attr(child) => {}
                _ => return Err(Bail),
            }
        }
        let attributes = self.attr_flags_plain(&child.attrs).1;
        if !self
            .separate_member_key_plain(child, suffix, attributes)
            .map_err(|_| Bail)?
        {
            return Ok(());
        }
        self.compile_element_value(id, is_data_container_name(child.name.as_str()))
    }

    /// Leaf value op (single placeholder content, no attribute text).
    fn compile_leaf_val(
        &mut self,
        slot: u16,
        empty_form: &[u8],
        container: bool,
    ) -> std::result::Result<(), Bail> {
        // A Data-container leaf (`<UserData>%n</UserData>`) re-enters the
        // flattening rules through its nested root; keep it on the fallback.
        if container {
            return Err(Bail);
        }
        self.core.flush_lit_run();
        let empty = self
            .core
            .side_range(|lits| lits.extend_from_slice(empty_form));
        self.leaf_slot(slot, false);
        self.push_leaf_val(slot, empty);
        Ok(())
    }

    /// Lets the value of a leaf at `slot` be a nested instance and, when `expandable`, an
    /// array. Separate mode takes neither: it renders nested instances only as
    /// `JOp::SlotChild` (see `separate_clone_cost`).
    fn leaf_slot(&mut self, slot: u16, expandable: bool) {
        if !self.separate {
            self.core.slots.elems.push((slot, 0));
            if expandable {
                self.core.slots.expand.push((slot, 0));
            }
        }
    }

    fn constrain(&mut self, constraint: SlotConstraint) {
        self.core.slots.constraints.push(constraint.entry());
    }

    /// `JOp::Elem` for `<Tag attr=%a ...>%c?</Tag>` shapes.
    ///
    /// The caller decides leaf-vs-object form; literal attribute members are
    /// emitted unconditionally here, which is what makes static attribute
    /// text force the object form at run time.
    fn compile_elem_op(
        &mut self,
        element: &'t Element<'a>,
        content: Option<u16>,
        separate_suffix: Option<u32>,
    ) -> std::result::Result<(), Bail> {
        let attrs_start = self.core.parts.len() as u32;
        self.core.flush_lit_run();
        for attr in &element.attrs {
            self.core.check_size().map_err(|_| Bail)?;
            let n_ph = attr
                .value
                .iter()
                .filter(|n| matches!(n, Node::Placeholder(_)))
                .count();
            match n_ph {
                0 => {
                    if !attr.value.iter().any(literal_nonempty) {
                        continue; // statically empty: never a member
                    }
                    // Pre-render `"name":value` via the materialized layer.
                    write_json_key(&mut self.core.lits, attr.name.as_str().as_bytes(), 0);
                    let number = self
                        .try_as_number_plain(&attr.value, false)
                        .map_err(|_| Bail)?;
                    if !number {
                        self.core.lits.push(b'"');
                        self.text_content_plain(&attr.value, false)
                            .map_err(|_| Bail)?;
                        self.core.lits.push(b'"');
                    }
                    let lit_member = self.core.take_lit_run();
                    self.core.parts.push(JAttrPart::Literal(lit_member));
                }
                1 if attr.value.len() == 1 => {
                    let Node::Placeholder(ph) = &attr.value[0] else {
                        return Err(Bail);
                    };
                    let name = attr.name.as_str().as_bytes();
                    let key = self.core.side_range(|lits| write_json_key(lits, name, 0));
                    self.constrain(SlotConstraint::ForbidElem(ph.id));
                    self.core
                        .parts
                        .push(JAttrPart::Placeholder { key, slot: ph.id });
                }
                _ => return Err(Bail),
            }
        }
        if let Some(slot) = content {
            self.constrain(SlotConstraint::ForbidElem(slot));
        }
        let key = match separate_suffix {
            None => LitRange(0, 0),
            Some(suffix) => self.core.side_range(|lits| {
                write_member_stem(lits, element.name.as_str().as_bytes(), suffix);
            }),
        };
        self.core.ops.push(JOp::Elem {
            attrs: LitRange(attrs_start, self.core.parts.len() as u32),
            content,
            key,
        });
        Ok(())
    }

    /// Static-layout object: literal element children (each a member), plus
    /// optional trailing placeholder children (`SlotChild`).
    ///
    /// A member whose element depends on a value compiles behind a `JOp::Depends`, which leaves
    /// it out when the value is NULL, as the tree walker does. That must not change the other
    /// members' keys, so such templates take the tree walkers when a member left out would
    /// change the `_N` suffix of another, a sibling `Data` aggregation or the named form.
    fn compile_object_body(
        &mut self,
        element: &'t Element<'a>,
        container: bool,
        ph_attrs: bool,
    ) -> std::result::Result<(), Bail> {
        if ph_attrs {
            return Err(Bail); // object with placeholder attrs: fallback
        }
        // Members that each depend on a value can all be left out, which leaves an element
        // without attributes `null`: `JOp::LeftOut` writes that then.
        let attrs_text = !self.separate && self.attr_flags_plain(&element.attrs).1;
        let left_out = (children_all_depend(self.tree().arena(), element)? && !attrs_text)
            .then(|| self.core.open_guard());
        self.core.lits.push(b'{');
        let mut members = Members::default();

        // `#attributes` for literal attrs (static decision + static bytes).
        let has_attributes = !self.separate
            && !element.attrs.is_empty()
            && self.attrs_object_plain(&element.attrs).map_err(|_| Bail)?;
        members.certain |= has_attributes;

        // Flattening / positional decisions are compile-time: literal `Data`
        // children only (placeholder `Data` shapes bail via classify above).
        let mut flatten_named = false;
        let mut dependent_data = false;
        if container {
            for node in &element.children {
                if let Node::Element(id) = node {
                    let child = self.element_ref(*id);
                    if !is_data_element_name(child.name.as_str()) {
                        continue;
                    }
                    dependent_data |= child.dependency.is_some();
                    if let Some(attr) = child.attrs.iter().find(|a| a.name.as_str() == "Name") {
                        if attr.value.iter().any(is_placeholder) {
                            return Err(Bail); // dynamic Data names: fallback
                        }
                        flatten_named |= attr.value.iter().any(literal_nonempty);
                    }
                }
            }
        }
        if flatten_named && dependent_data {
            return Err(Bail); // leaving a named Data out could change the form: fallback
        }

        // The compiler numbers element names and `Data` names apart, each as often as it
        // repeats. `self.keys` are the members' keys as the materialized layer writes them:
        // where the two differ (a key that two kinds of member would share, or a name that is a
        // numbered key), that layer writes the record. (Bailing leaves the object open, and
        // ends the compilation.)
        let outer_keys = self.keys.open();
        let mut data_names = NameCounts::new(Vec::new());
        if has_attributes && flatten_named {
            // A `Data` can be named anything, this key too. No element can.
            self.keys.reserve(b"#attributes");
        }
        let positional_data: Vec<ElementId> = if container && !flatten_named {
            element
                .children
                .iter()
                .filter_map(|n| match n {
                    Node::Element(id)
                        if is_data_element_name(self.element_ref(*id).name.as_str()) =>
                    {
                        Some(*id)
                    }
                    _ => None,
                })
                .collect()
        } else {
            Vec::new()
        };
        if positional_data.len() > 1 && dependent_data {
            return Err(Bail); // leaving a Data out would change the aggregation: fallback
        }
        let mut positional_emitted = false;

        // Compile-time `_N` suffix counting for static members.
        let mut static_names = NameCounts::new(Vec::new());

        let mut seen_slot_child = false;
        for (index, node) in element.children.iter().enumerate() {
            self.core.check_size().map_err(|_| Bail)?;
            match node {
                Node::Element(id) => {
                    if seen_slot_child {
                        return Err(Bail); // static member after dynamic: comma hazard
                    }
                    let child = self.element_ref(*id);
                    let cname = child.name.as_str();
                    let dependency = child.dependency;
                    if container && is_data_element_name(cname) {
                        if flatten_named {
                            let name =
                                data_name(child).filter(|name| name.iter().any(literal_nonempty));
                            let Some(name) = name else {
                                if child.attrs.is_empty() && child.children.is_empty() {
                                    continue; // nothing to write
                                }
                                return Err(Bail); // an element member: the tree's walk
                            };
                            if child.attrs.len() > 1 {
                                return Err(Bail);
                            }
                            // Data of one name in a row are an array: the tree's walk writes it.
                            if self.data_run(name, &element.children[index + 1..]) > 1 {
                                return Err(Bail);
                            }
                            self.member_comma(&mut members, false);
                            let suffix = self.data_key_plain(name).map_err(|_| Bail)?;
                            if suffix != data_names.next_suffix(DataName::new(name)) {
                                return Err(Bail);
                            }
                            self.compile_data_value(*id, false)?;
                        } else if !positional_emitted && !positional_data.is_empty() {
                            positional_emitted = true;
                            // A dependent Data is the only one (above).
                            self.compile_member(&mut members, dependency, |c| {
                                c.core.lits.extend_from_slice(b"\"Data\":{\"#text\":");
                                if positional_data.len() == 1 {
                                    // Sole positional Data: a string array here
                                    // aggregates into a JSON array value, so the
                                    // slot is expandable.
                                    c.compile_data_value(positional_data[0], true)?;
                                } else {
                                    c.core.lits.push(b'[');
                                    for (i, did) in positional_data.iter().enumerate() {
                                        c.core.check_size().map_err(|_| Bail)?;
                                        if i > 0 {
                                            c.core.lits.push(b',');
                                        }
                                        c.compile_data_value(*did, false)?;
                                    }
                                    c.core.lits.push(b']');
                                }
                                c.core.lits.push(b'}');
                                Ok(())
                            })?;
                        }
                        continue;
                    }
                    // Normal member. Leaving one out mustn't change another's `_N` suffix, so
                    // no member whose name repeats may be one an instance can leave out.
                    // In separate mode a name that ends as an attributes key or a numbered key
                    // does, or one beside `Data` names, can make `Keys` number a key that the
                    // count here doesn't: such templates keep the tree walker.
                    if self.separate && (flatten_named || ends_as_a_made_key(cname.as_bytes())) {
                        return Err(Bail);
                    }
                    let suffix = self.static_suffix(&mut static_names, cname.as_bytes())?;
                    if suffix > 0
                        && (dependency.is_some()
                            || element.children[..index].iter().any(|node| {
                                matches!(node, Node::Element(id)
                                    if self.element_ref(*id).name.as_str() == cname
                                        && self.element_ref(*id).dependency.is_some())
                            }))
                    {
                        return Err(Bail);
                    }
                    self.compile_member(&mut members, dependency, |c| {
                        if c.separate && !child.attrs.is_empty() {
                            return c.compile_separate_member(*id, suffix);
                        }
                        write_json_key(&mut c.core.lits, cname.as_bytes(), suffix);
                        c.compile_element_value(*id, is_data_container_name(cname))
                    })?;
                }
                Node::Placeholder(ph) => {
                    if seen_slot_child {
                        return Err(Bail); // dynamic same-name suffixing needs runtime state
                    }
                    // Its comma and `_N` suffix are decided here, so no member before it may be
                    // left out.
                    if members.possible {
                        return Err(Bail);
                    }
                    // Its key is its name, numbered after the members of that name: it mustn't
                    // be able to be the key of another member, a `Data`'s name or a numbered
                    // one, nor a member's name its numbered key.
                    if flatten_named
                        || static_names
                            .iter()
                            .any(|(name, count)| count > 1 || ends_in_a_number(name))
                    {
                        return Err(Bail);
                    }
                    // Dynamic member: nested-instance value (or absent).
                    self.core.flush_lit_run();
                    let static_names = self.core.side_range(|lits| {
                        for (name, _) in static_names.iter() {
                            lits.extend((name.len() as u32).to_le_bytes());
                            lits.extend_from_slice(name);
                        }
                    });
                    self.constrain(SlotConstraint::ElemOrEmpty(ph.id));
                    self.core.slots.elems.push((ph.id, 0));
                    self.core.ops.push(JOp::SlotChild {
                        slot: ph.id,
                        static_names,
                        lead_comma: members.certain,
                    });
                    seen_slot_child = true;
                }
                other => {
                    if literal_nonempty(other) {
                        return Err(Bail); // would force #text: fallback
                    }
                }
            }
        }
        self.keys.close(outer_keys);
        self.core.lits.push(b'}');
        if let Some(at) = left_out {
            self.core.flush_lit_run();
            let empty = self.core.side_range(|lits| lits.extend_from_slice(b"null"));
            let deps = self.core.children_deps(self.tree().arena(), element);
            self.core.close_guard(at, |len, open| JOp::LeftOut {
                deps,
                len,
                empty,
                open,
            });
        }
        Ok(())
    }

    /// The number of the element name `name` in the open object, by its count in `static_names`,
    /// if the materialized layer numbers it the same. Each level of a deep template keeps
    /// `compile_object_body`'s frame on the stack, and `NameCounts::next_suffix`, which is always
    /// inlined, would make it larger in a debug build.
    fn static_suffix(
        &mut self,
        static_names: &mut NameCounts<&'t [u8]>,
        name: &'t [u8],
    ) -> std::result::Result<u32, Bail> {
        let suffix = static_names.next_suffix(name);
        if self.keys.suffix(name, false) != suffix {
            return Err(Bail);
        }
        Ok(suffix)
    }

    /// The comma before an object member: none before the first, a literal one after a member
    /// that is always written, and `JOp::Comma` while those before may all have been left out.
    /// `dependent`: whether an instance can leave this member out.
    fn member_comma(&mut self, members: &mut Members, dependent: bool) {
        if members.certain {
            self.core.lits.push(b',');
        } else if members.possible {
            self.core.flush_lit_run();
            self.core.ops.push(JOp::Comma);
        }
        if dependent {
            members.possible = true;
        } else {
            members.certain = true;
        }
    }

    /// One object member with its comma, `write` compiling its key and value. One whose element
    /// depends on a value compiles behind a `JOp::Depends`, which leaves it out when the value
    /// is NULL, or as a dependent `JOp::LeafVal` when it holds that value.
    fn compile_member(
        &mut self,
        members: &mut Members,
        dependency: Option<u16>,
        write: impl FnOnce(&mut Self) -> std::result::Result<(), Bail>,
    ) -> std::result::Result<(), Bail> {
        let guard = dependency.map(|slot| (self.core.open_guard(), slot));
        self.member_comma(members, dependency.is_some());
        write(self)?;
        if let Some((at, slot)) = guard {
            self.core.close_depends(at, slot);
        }
        Ok(())
    }

    /// `render_data_element_value` for a literal `<Data ...>` child: leaf
    /// placeholder -> LeafVal with `""` empty form; literal-only -> rendered
    /// at compile time; anything else bails.
    fn compile_data_value(
        &mut self,
        id: ElementId,
        expandable: bool,
    ) -> std::result::Result<(), Bail> {
        let element = self.element_ref(id);
        if !subtree_varies(self.tree(), element) {
            return self.data_element_value_plain(element).map_err(|_| Bail);
        }
        if element.children.len() == 1
            && let Node::Placeholder(ph) = &element.children[0]
        {
            self.core.flush_lit_run();
            let empty = self.core.side_range(|lits| lits.extend_from_slice(b"\"\""));
            self.leaf_slot(ph.id, expandable);
            self.push_leaf_val(ph.id, empty);
            return Ok(());
        }
        Err(Bail)
    }
}

// ---------------------------------------------------------------------------
// JSON executor
// ---------------------------------------------------------------------------

/// The same executors consume either the CLI's checked byte spans or values
/// already validated by the record iterator. Implementations are specialized
/// at compile time; the decoded path never reads substitution bytes again.
pub(crate) trait ValueSource<'a> {
    type Scope: Copy;
    type Value;
    fn slots(&self, scope: Self::Scope) -> &[Self::Value];
    fn empty(&self, slot: &Self::Value) -> bool;
    /// Whether the value is NULL, which leaves out the elements that depend on it.
    fn null(&self, slot: &Self::Value) -> bool;
    fn element(&self, slot: &Self::Value) -> bool;
    fn array(&self, slot: &Self::Value) -> Option<impl ExactSizeIterator<Item = Utf16LeSlice<'a>>>;
    fn bare(&self, slot: &Self::Value) -> bool;
    fn write(
        &self,
        slot: &Self::Value,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
        mode: StringEscapeMode,
    ) -> Result<()>;
    #[inline(always)]
    fn write_json_scalar(
        &self,
        s: &Self::Value,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let quoted = !self.bare(s);
        if quoted {
            out.push(b'"');
        }
        self.write(s, vr, out, StringEscapeMode::Json)?;
        if quoted {
            out.push(b'"');
        }
        Ok(())
    }
    fn nested(&self, slot: &Self::Value) -> Option<Instance<Self::Scope>>;
    /// A decoded embedded fragment: its arena and top-level elements.
    fn fragment<'s>(
        &'s self,
        _slot: &'s Self::Value,
    ) -> Option<(&'s IrArena<'a>, &'s &'a [ElementId])> {
        None
    }
    fn bytes(&self, _slot: &Self::Value) -> Option<&'a [u8]> {
        None
    }
    /// What rendering this record may still spend.
    fn budget(&self) -> &Budget;
    /// An executor starts `instance`: writes its output up to the payload's op from the
    /// previous record's, when that fits, and returns how many ops that covered (see `prefix`).
    fn replay_prefix(
        &self,
        _instance: Instance<Self::Scope>,
        _vr: &mut ValueRenderer,
        _out: &mut Vec<u8>,
    ) -> Result<usize> {
        Ok(0)
    }
    /// The executor reached op `op`, which renders a nonempty payload in element position
    /// after `out`.
    fn reached_payload(&self, _op: usize, _out: &[u8]) {}
}

struct RawValues<'s, 'a> {
    pf: &'s Preflight<'a>,
    data: &'a [u8],
    /// A copy of the record's budget: the executors run faster with one of their own (0.8% of
    /// the instructions on `security_big_sample.evtx`).
    budget: Budget,
    /// The program cache's plan (see `prefix`), and whether the outer instance records it.
    plan: &'s RefCell<Plan>,
    recording: Cell<bool>,
}

impl<'a> RawValues<'_, 'a> {
    /// While recording, value `s` wrote `out[from..to]`.
    #[cold]
    #[inline(never)]
    fn record(&self, s: &RawSlot, from: usize, to: usize, mode: StringEscapeMode) {
        if !self.plan.borrow_mut().record(s, from, to, mode) {
            self.recording.set(false);
        }
    }

    /// Substitution `id` of an instance, as `mta::SystemFields` reads it: decoded the way the
    /// record's tree holds it.
    fn mta_value<'s, P: TemplateProgram>(
        &'s self,
        slots: &[RawSlot],
        id: u16,
        progs: &'s ProgramCache<P>,
        chunk: &'a EvtxChunk<'a>,
    ) -> mta::Value<'s> {
        let Some(s) = slots.get(usize::from(id)) else {
            return mta::Value::None;
        };
        if self.pf.slot_empty(s, self.data) {
            return mta::Value::None;
        }
        if s.ty == value_ty::BIN_XML {
            let nested = s.nested_idx().map(|i| self.pf.nested[i].prog);
            return mta::Value::Element(nested.map(|prog| progs.programs[prog].root_name()));
        }
        let value = BinXmlValueType::from_u8(s.ty).and_then(|ty| {
            let mut cursor = ByteCursor::with_pos(s.bytes(self.data), 0).ok()?;
            let ansi_codec = chunk.settings.get_ansi_codec();
            let size = Some(s.len);
            BinXmlValue::deserialize_value_type_cursor_in(
                &ty,
                &mut cursor,
                size,
                ansi_codec,
                &chunk.arena,
            )
            .ok()
        });
        value.map_or(mta::Value::None, mta::Value::Scalar)
    }
}

impl<'a> ValueSource<'a> for RawValues<'_, 'a> {
    type Scope = SlotRange;
    type Value = RawSlot;
    #[inline(always)]
    fn slots(&self, scope: SlotRange) -> &[RawSlot] {
        &self.pf.slots[scope.0 as usize..scope.1 as usize]
    }
    #[inline(always)]
    fn empty(&self, s: &RawSlot) -> bool {
        self.pf.slot_empty(s, self.data)
    }
    #[inline(always)]
    fn null(&self, s: &RawSlot) -> bool {
        // A BinXML value with no bytes decodes as NULL (`validate_tpl_instance`), and so
        // renders as one: it is one here too.
        s.ty == value_ty::NULL || (s.ty == value_ty::BIN_XML && s.len == 0)
    }
    #[inline(always)]
    fn element(&self, s: &RawSlot) -> bool {
        s.is_binxml_payload()
    }
    #[inline(always)]
    fn array(&self, s: &RawSlot) -> Option<impl ExactSizeIterator<Item = Utf16LeSlice<'a>>> {
        (s.ty == value_ty::STR_ARRAY).then(|| {
            self.pf.str_array_items(s).iter().map(|&(off, len)| {
                Utf16LeSlice::new(
                    &self.data[off as usize..off as usize + usize::from(len)],
                    usize::from(len) / 2,
                )
            })
        })
    }
    #[inline(always)]
    fn bare(&self, s: &RawSlot) -> bool {
        json_bare_type(s.ty)
    }
    #[inline(always)]
    fn write(
        &self,
        s: &RawSlot,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
        mode: StringEscapeMode,
    ) -> Result<()> {
        let from = out.len();
        // Leave short strings to the formatter's ASCII path.
        if s.ty == value_ty::UTF16_STRING && usize::from(s.len) > SHORT_ASCII_BYTES {
            self.pf.text.write(s.bytes(self.data), vr, out, mode)?;
        } else {
            vr.write_raw_value_text(
                out,
                s.ty,
                s.bytes(self.data),
                s.ansi_idx().map(|i| self.pf.ansi(i)),
                mode,
            )?;
        }
        if self.recording.get() {
            self.record(s, from, out.len(), mode);
        }
        Ok(())
    }
    #[inline(always)]
    fn nested(&self, s: &RawSlot) -> Option<Instance> {
        // Every caller calls `reached_payload` first, which ends any recording, so no plan
        // covers an element.
        debug_assert!(!self.recording.get());
        s.nested_idx().map(|i| self.pf.nested[i])
    }
    #[inline(always)]
    fn bytes(&self, s: &RawSlot) -> Option<&'a [u8]> {
        Some(s.bytes(self.data))
    }
    #[inline(always)]
    fn budget(&self) -> &Budget {
        &self.budget
    }
    #[inline(always)]
    fn replay_prefix(
        &self,
        instance: Instance,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
    ) -> Result<usize> {
        // Only the outer instance: nested ones start after its slots.
        if instance.slots.0 != 0 {
            return Ok(0);
        }
        let slots = self.slots(instance.slots);
        let start =
            self.plan
                .borrow_mut()
                .start(instance.prog, slots, self.pf.root, self.data, vr, out)?;
        Ok(match start {
            Start::Replayed(ops) => ops,
            Start::Recording => {
                self.recording.set(true);
                0
            }
            Start::Skipped => 0,
        })
    }
    #[inline(always)]
    fn reached_payload(&self, op: usize, out: &[u8]) {
        if self.recording.replace(false) {
            self.plan.borrow_mut().finish(op, out);
        }
    }
}

struct DecodedValues<'s, 'a> {
    content: &'s TemplateContent<'a>,
    nested: &'s mut Vec<Option<Instance<usize>>>,
    /// As in `RawValues`.
    budget: Budget,
}

impl<'a> ValueSource<'a> for DecodedValues<'_, 'a> {
    type Scope = usize;
    type Value = ValidatedValue<'a>;
    #[inline(always)]
    fn slots(&self, scope: usize) -> &[ValidatedValue<'a>] {
        &self.content.instance(scope).values
    }
    #[inline(always)]
    fn empty(&self, s: &Self::Value) -> bool {
        match s {
            ValidatedValue::Scalar(v) => crate::model::ir::is_optional_empty(v),
            _ => false,
        }
    }
    #[inline(always)]
    fn null(&self, s: &Self::Value) -> bool {
        matches!(s, ValidatedValue::Scalar(BinXmlValue::NullType))
    }
    #[inline(always)]
    fn element(&self, s: &Self::Value) -> bool {
        !matches!(s, ValidatedValue::Scalar(_))
    }
    #[inline(always)]
    fn array(&self, s: &Self::Value) -> Option<impl ExactSizeIterator<Item = Utf16LeSlice<'a>>> {
        match s {
            ValidatedValue::Scalar(BinXmlValue::StringArrayType(items)) => {
                Some(items.iter().copied())
            }
            _ => None,
        }
    }
    #[inline(always)]
    fn bare(&self, s: &Self::Value) -> bool {
        matches!(s, ValidatedValue::Scalar(value) if json_bare_value(value))
    }
    #[inline(always)]
    fn write(
        &self,
        s: &Self::Value,
        vr: &mut ValueRenderer,
        out: &mut Vec<u8>,
        mode: StringEscapeMode,
    ) -> Result<()> {
        let ValidatedValue::Scalar(value) = s else {
            return Err(unresolved_placeholder());
        };
        // `prepare` takes arrays only at expand slots, which have no other op (see
        // `each_slot_once`).
        debug_assert!(
            !matches!(value, BinXmlValue::StringArrayType(_)),
            "array substitution outside its expand op"
        );
        vr.write_value_text(out, value, mode)
    }
    #[inline(always)]
    fn nested(&self, s: &Self::Value) -> Option<Instance<usize>> {
        match s {
            ValidatedValue::Template(id) => self.nested[*id],
            _ => None,
        }
    }
    #[inline(always)]
    fn fragment<'s>(
        &'s self,
        s: &'s Self::Value,
    ) -> Option<(&'s IrArena<'a>, &'s &'a [ElementId])> {
        match s {
            ValidatedValue::Fragment(roots) => Some((&self.content.frags, roots)),
            _ => None,
        }
    }
    #[inline(always)]
    fn budget(&self) -> &Budget {
        &self.budget
    }
}

impl<'a> DecodedValues<'_, 'a> {
    fn render<P: StoredProgram>(
        &mut self,
        chunk: &'a EvtxChunk<'a>,
        progs: &mut ProgramCache<P>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let Some(instance) = self.prepare(usize::MAX, 0, 0, true, chunk, progs) else {
            return Ok(false);
        };
        exec_or_rollback(
            instance,
            progs,
            self,
            chunk,
            None,
            &mut ValueRenderer::new(),
            out,
        )
    }

    /// Check program compatibility only. All values, nested templates and
    /// fragments have already been decoded and validated by the iterator.
    fn prepare<P: StoredProgram>(
        &mut self,
        scope: usize,
        depth: usize,
        indent: u16,
        root: bool,
        chunk: &'a EvtxChunk<'a>,
        progs: &mut ProgramCache<P>,
    ) -> Option<Instance<usize>> {
        use BinXmlValue::*;
        if depth > MAX_FAST_LANE_NESTING {
            return None;
        }
        let input = self.content.instance(scope);
        let prog = get_or_compile(
            chunk,
            (input.offset, indent, root),
            progs,
            TemplateSource::Validated(input.template, input.stats.has_literal_array),
        )?;
        if (input.has_templates || input.has_fragments)
            && progs.programs[prog].separate_attributes()
        {
            // Building the tree builds every nested template, used or not, and a JSON program
            // renders no fragment. So a separate-attributes program takes only the nested
            // instance it renders, for its charge to be what building would charge.
            let rendered =
                (progs.programs[prog].slots().elems().first()).map(|&(id, _)| usize::from(id));
            if input.values.iter().enumerate().any(|(i, v)| match v {
                ValidatedValue::Scalar(_) => false,
                ValidatedValue::Template(_) => Some(i) != rendered,
                ValidatedValue::Fragment(_) => true,
            }) {
                return None;
            }
        }
        if input.has_arrays {
            for (i, value) in input.values.iter().enumerate() {
                if let ValidatedValue::Scalar(value) = value
                    && value.expandable_array_len().is_some()
                {
                    match value {
                        StringArrayType(items)
                            if !items.is_empty()
                                && u16::try_from(i)
                                    .ok()
                                    .is_some_and(|i| progs.programs[prog].slots().expands(i)) => {}
                        _ => return None,
                    }
                }
            }
        }
        if input.has_templates || input.has_fragments {
            for item in 0..progs.programs[prog].slots().elems().len() {
                let (id, child_indent) = progs.programs[prog].slots().elems()[item];
                match input.values.get(usize::from(id)) {
                    Some(ValidatedValue::Template(id)) => {
                        let child =
                            self.prepare(*id, depth + 1, child_indent, false, chunk, progs)?;
                        self.nested[*id] = Some(child);
                    }
                    Some(ValidatedValue::Fragment(_)) if !P::ALLOW_GENERIC_FRAGS => return None,
                    _ => {}
                }
            }
        }
        for constraint in progs.programs[prog].constraints() {
            if let Some(slot) = input.values.get(usize::from(constraint.slot()))
                && constraint.violated(self.element(slot), || self.empty(slot))
            {
                return None;
            }
        }
        Some(Instance { prog, slots: scope })
    }
}

pub(crate) fn try_render_validated<'a>(
    content: &TemplateContent<'a>,
    chunk: &'a EvtxChunk<'a>,
    caches: &mut RenderCaches,
    json: bool,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<bool> {
    caches.nested.clear();
    caches.nested.resize(content.nested.len(), None);
    let mut values = DecodedValues {
        content,
        nested: &mut caches.nested,
        budget: budget.clone(),
    };
    let rendered = if json {
        values.render(chunk, &mut caches.json, out)
    } else {
        values.render(chunk, &mut caches.xml, out)
    };
    budget.nodes.set(values.budget.nodes.get());
    rendered
}

/// Renders a live record straight from its bytes with the programs that
/// `caches` already holds, as `try_render_validated` renders a decoded one.
/// This is `try_render_compiled` with no template cache: a miss returns
/// `Ok(false)` and spends nothing.
pub(crate) fn try_render_cached<'a>(
    raw: &RawRecord<'_>,
    chunk: &'a EvtxChunk<'a>,
    caches: &mut RenderCaches,
    json: bool,
    renderer: &mut CompiledRenderer<'a>,
    budget: &Budget,
    out: &mut Vec<u8>,
) -> Result<bool> {
    if json {
        try_render_compiled(raw, chunk, None, &mut caches.json, renderer, budget, out)
    } else {
        try_render_compiled(raw, chunk, None, &mut caches.xml, renderer, budget, out)
    }
}

/// Whether `ty` renders as a bare JSON number/bool (`write_value_as_number`).
fn json_bare_type(ty: u8) -> bool {
    matches!(ty, value_ty::INT8..=value_ty::UINT64 | value_ty::BOOL)
}

fn json_bare_value(value: &BinXmlValue<'_>) -> bool {
    use BinXmlValue::*;
    matches!(
        value,
        Int8Type(_)
            | UInt8Type(_)
            | Int16Type(_)
            | UInt16Type(_)
            | Int32Type(_)
            | UInt32Type(_)
            | Int64Type(_)
            | UInt64Type(_)
            | BoolType(_)
    )
}

fn exec_json<'a, V: ValueSource<'a>>(
    instance: Instance<V::Scope>,
    progs: &JsonProgramCache,
    pf: &V,
    vr: &mut ValueRenderer,
    out: &mut Vec<u8>,
) -> Result<()> {
    // Instances can share a program.
    pf.budget().check(out.len())?;
    let prog = &progs.programs[instance.prog];
    if prog.clone_cost != 0 {
        pf.budget().build(prog.clone_cost)?;
    }
    let lits = &prog.lits;
    let slots = pf.slots(instance.slots);
    let slot_at = |id: u16| slots.get(usize::from(id));

    let null = |slot: u16| slot_at(slot).is_some_and(|s| pf.null(s));
    let replayed = pf.replay_prefix(instance, vr, out)?;
    let mut ops = prog.ops.get(replayed..).ok_or_else(prefix::stale)?.iter();
    while let Some(op) = ops.next() {
        match op {
            JOp::Lit(r) => r.write(lits, out),
            JOp::Depends { slot, len, open } => {
                if null(*slot) {
                    skip(&mut ops, *len);
                } else {
                    open.write(lits, out);
                }
            }
            JOp::LeftOut {
                deps,
                len,
                empty,
                open,
            } => {
                if (deps.of(prog.slots.deps()).iter()).all(|&(slot, _)| null(slot)) {
                    empty.write(lits, out);
                    skip(&mut ops, *len);
                } else {
                    open.write(lits, out);
                }
            }
            JOp::Comma => {
                if out.last() != Some(&b'{') {
                    out.push(b',');
                }
            }
            JOp::LeafVal {
                prefix,
                slot,
                empty,
                dependent,
            } => {
                if *dependent && null(*slot) {
                    continue;
                }
                let before = out.len();
                prefix.write(lits, out);
                match slot_at(*slot) {
                    None => empty.write(lits, out),
                    Some(s) => {
                        if let Some(items) = pf.array(s) {
                            // Positional-Data aggregation: one item renders bare
                            // (like an unexpanded scalar), more become a JSON array.
                            // Items are strings, so they are always quoted.
                            let multi = items.len() > 1;
                            if multi {
                                out.push(b'[');
                            }
                            for (i, item) in items.enumerate() {
                                if i > 0 {
                                    out.push(b',');
                                }
                                out.push(b'"');
                                vr.write_value_text(
                                    out,
                                    &BinXmlValue::StringType(item),
                                    StringEscapeMode::Json,
                                )?;
                                out.push(b'"');
                            }
                            if multi {
                                out.push(b']');
                            }
                        } else if pf.empty(s) {
                            empty.write(lits, out);
                        } else if pf.element(s) {
                            // A plan ends before this op's key.
                            pf.reached_payload(prog.ops.len() - ops.len() - 1, &out[..before]);
                            let Some(inst) = pf.nested(s) else {
                                return Err(unresolved_nested_json());
                            };
                            out.push(b'{');
                            out.push(b'"');
                            out.extend_from_slice(progs.programs[inst.prog].root_name());
                            out.extend_from_slice(b"\":");
                            exec_json(inst, progs, pf, vr, out)?;
                            out.push(b'}');
                        } else {
                            pf.write_json_scalar(s, vr, out)?;
                        }
                    }
                }
            }
            JOp::Elem {
                attrs,
                content,
                key,
            } => {
                // The attributes with a value, in `{"#attributes":{…}` or `"K_attributes":{…}`,
                // then the value as `"#text":…` or `"K":…`, which is `null` when neither has one.
                let separate = key.0 != key.1;
                let mut wrote = false;
                for part in attrs.of(&prog.parts) {
                    let (member, value) = match *part {
                        JAttrPart::Literal(member) => (member, None),
                        JAttrPart::Placeholder { key, slot } => {
                            let Some(s) = slot_at(slot).filter(|s| !pf.empty(*s)) else {
                                continue;
                            };
                            (key, Some(s))
                        }
                    };
                    if wrote {
                        out.push(b',');
                    } else if separate {
                        key.write(lits, out);
                        out.extend_from_slice(b"_attributes\":{");
                    } else {
                        out.extend_from_slice(b"{\"#attributes\":{");
                    }
                    wrote = true;
                    member.write(lits, out);
                    if let Some(s) = value {
                        pf.write_json_scalar(s, vr, out)?;
                    }
                }
                if wrote {
                    out.push(b'}');
                }
                let value = content.and_then(|c| slot_at(c).filter(|s| !pf.empty(*s)));
                if !wrote || value.is_some() {
                    if separate {
                        if wrote {
                            out.push(b',');
                        }
                        key.write(lits, out);
                        out.extend_from_slice(b"\":");
                    } else if wrote {
                        out.extend_from_slice(b",\"#text\":");
                    }
                    if let Some(s) = value {
                        pf.write_json_scalar(s, vr, out)?;
                    } else {
                        out.extend_from_slice(b"null");
                    }
                }
                if !separate && wrote {
                    out.push(b'}');
                }
            }
            JOp::SlotChild {
                slot,
                static_names,
                lead_comma,
            } => {
                let Some(s) = slot_at(*slot) else { continue };
                if pf.empty(s) || !pf.element(s) {
                    continue; // constraint guarantees elem-or-empty
                }
                pf.reached_payload(prog.ops.len() - ops.len() - 1, out);
                let Some(inst) = pf.nested(s) else {
                    return Err(unresolved_nested_json());
                };
                let name = progs.programs[inst.prog].root_name();
                // `_N` suffix: static members first, then prior dynamics.
                let mut names = static_names.of(lits);
                let mut named = false;
                while let Some((len, rest)) = names.split_first_chunk::<4>()
                    && let Some((n, rest)) =
                        rest.split_at_checked(u32::from_le_bytes(*len) as usize)
                {
                    named |= n == name;
                    names = rest;
                }
                // Prior dynamic same-name members would need scratch state; the
                // compiler admits at most one SlotChild per object.
                if *lead_comma {
                    out.push(b',');
                }
                write_json_key(out, name, u32::from(named));
                exec_json(inst, progs, pf, vr, out)?;
            }
        }
    }
    Ok(())
}

/// Benchmark-only entry to the JSON text-content path.
#[cfg(feature = "bench")]
pub(crate) fn bench_json_text_content(out: &mut Vec<u8>, nodes: &[Node<'_>]) -> Result<()> {
    let budget = Budget::new(out.len());
    let bump = Bump::new();
    let mut c = JsonCompiler::new(None, std::mem::take(out), false, budget, &bump);
    let res = c.text_content_plain(nodes, false);
    *out = c.core.lits;
    res
}

// ---------------------------------------------------------------------------
// JSON materialized layer (the old JsonEmitter semantics over plain nodes).
//
// This layer is the sole behavioral source of truth for JSON text: both the
// slow lane (`JsonProgram::render_tree`) and the compiler's pre-rendering of literal
// content go through these `*_plain` methods, so the two lanes cannot drift.
// ---------------------------------------------------------------------------
//
// These methods are the single implementation of JSON record rendering: the
// slow lane walks fully materialized trees through them, and the compiler
// calls them for placeholder-free pieces (subtrees, literal attributes,
// literal `Data` elements). Placeholder nodes are real errors here, mirroring
// the legacy emitter's behavior on materialized trees.

impl<'t, 'a> JsonCompiler<'t, 'a> {
    /// `,"<root>":<value>`: the root as one more member of an enclosing object.
    fn render_member_plain(&mut self) -> Result<()> {
        let root = self.tree().root_element();
        self.core.visit(root)?;
        self.core.lits.push(b',');
        self.key_with_suffix_plain(root.name.as_str(), 0);
        self.write_element_value_with(root, false, false, false)?;
        self.core.check_size()
    }

    /// Mirrors `render_json_with_scope` for a materialized tree.
    fn render_root_plain(&mut self) -> Result<()> {
        let root = self.tree().root_element();
        self.core.visit(root)?;
        self.core.lits.push(b'{');
        self.root_key_plain(root)?;
        self.write_element_value_with(root, false, self.separate, false)?;
        self.core.lits.push(b'}');
        self.core.check_size()
    }

    /// The root's key, after its attributes' member in separate-attributes mode. Shared with
    /// the compiler, which writes it the same way.
    fn root_key_plain(&mut self, root: &Element<'a>) -> Result<()> {
        if self.separate && self.separate_attrs_plain(root, 0)? {
            self.core.lits.push(b',');
        }
        self.key_with_suffix_plain(root.name.as_str(), 0);
        Ok(())
    }

    fn element_ref(&self, id: ElementId) -> &'t Element<'a> {
        self.tree().arena().get(id).expect("invalid element id")
    }

    // --- small writers ---

    fn key_with_suffix_plain(&mut self, name: &str, suffix: u32) {
        write_json_key(&mut self.core.lits, name.as_bytes(), suffix);
    }

    /// A named `Data` member's key: its escaped name, numbered as `key_with_suffix_plain` numbers
    /// elements when `data_names` is set, and that number. Otherwise the name is known to be
    /// the only member of that name (see [`data_names_may_repeat`]).
    fn data_key_plain(&mut self, name: &[Node<'a>]) -> Result<u32> {
        self.core.lits.push(b'"');
        let start = self.core.lits.len();
        self.text_content_plain(name, false)?;
        let suffix = if self.data_names {
            self.keys.suffix_of_any(&self.core.lits[start..], false)
        } else {
            0
        };
        finish_json_key(&mut self.core.lits, suffix);
        Ok(suffix)
    }

    /// What a `Data` child is in a container's named form.
    fn named_data_plain(&mut self, data: &'t Element<'a>) -> NamedData<'t, 'a> {
        let name = data_name(data).filter(|name| self.has_text_content_plain(name));
        match name {
            Some(name) if !Self::has_attributes_beside_name(data) => NamedData::Named(name),
            None if !self.attr_flags_plain(&data.attrs).1
                && Self::content_layout_plain(data) == (false, false) =>
            {
                NamedData::Nothing
            }
            _ => NamedData::Element,
        }
    }

    /// Whether a `Data` has an attribute to write that isn't its `Name`. (`data_run` asks
    /// this of each `Data` of a run, so it doesn't charge the scan as `has_text_content_plain`
    /// does: the walk charges each of those elements when it writes it.)
    fn has_attributes_beside_name(data: &Element<'_>) -> bool {
        data.attrs
            .iter()
            .any(|a| a.name.as_str() != "Name" && a.value.iter().any(Self::node_is_content_plain))
    }

    /// How many `Data` elements in a row, one named `name` and those of `following` right after
    /// it, have that name. An array substitution makes one per value.
    fn data_run(&self, name: &[Node<'a>], following: &[Node<'a>]) -> usize {
        let same = following
            .iter()
            .filter_map(|node| match node {
                Node::Element(id) => Some(self.element_ref(*id)),
                _ => None,
            })
            .take_while(|e| {
                is_data_element_name(e.name.as_str())
                    && data_name(e) == Some(name)
                    && !Self::has_attributes_beside_name(e)
            })
            .count();
        1 + same
    }

    fn json_escaped_str_plain(&mut self, s: &str) -> Result<()> {
        self.core
            .vr
            .write_str_escaped(&mut self.core.lits, s, StringEscapeMode::Json)
    }

    fn json_text_plain(&mut self, text: &Text<'_>) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        match text {
            Text::Utf16(value) => self.core.vr.write_utf16_escaped(
                &mut self.core.lits,
                *value,
                StringEscapeMode::Json,
            ),
            Text::Utf8(value) => self.json_escaped_str_plain(value),
        }
    }

    /// Pre-render a bare JSON number/bool (see `json_bare_value`).
    fn value_as_number_plain(&mut self, value: &BinXmlValue<'_>) -> Result<bool> {
        if !json_bare_value(value) {
            return Ok(false);
        }
        self.core
            .vr
            .write_json_value_text(&mut self.core.lits, value)?;
        Ok(true)
    }

    // --- content scans (scan_class over plain nodes, ctx-None semantics) ---

    /// Mirrors `scan_class` with a materialized scope: is this node non-empty
    /// "text-like" content?
    fn node_is_content_plain(node: &Node<'_>) -> bool {
        match node {
            Node::Text(t) | Node::CData(t) => !t.is_empty(),
            Node::EntityRef(_) | Node::CharRef(_) => true,
            Node::Value(v) => !crate::model::ir::is_optional_empty(v),
            // Materialized trees should not contain placeholders; classify as
            // content so the emitting pass reports the error.
            Node::Placeholder(_) => true,
            Node::Element(_) | Node::PITarget(_) | Node::PIData(_) => false,
        }
    }

    /// Whether `nodes` has text. Every scan of an attribute's value starts here, so it charges
    /// the value's nodes on a tree that shares elements.
    fn has_text_content_plain(&mut self, nodes: &[Node<'_>]) -> bool {
        if self.core.shared {
            self.core.budget.charge(nodes.len());
        }
        nodes.iter().any(Self::node_is_content_plain)
    }

    /// Mirrors `content_layout`: `(has_text, has_element_child)`.
    fn content_layout_plain(element: &Element<'_>) -> (bool, bool) {
        let mut has_text = false;
        let mut has_element_child = element.has_element_child;
        for node in &element.children {
            if matches!(node, Node::Element(_)) {
                has_element_child = true;
            } else if Self::node_is_content_plain(node) {
                has_text = true;
            }
            if has_text && has_element_child {
                break;
            }
        }
        (has_text, has_element_child)
    }

    /// Mirrors `attr_flags`: `(has_any, has_any_non_empty_value)`.
    fn attr_flags_plain(&mut self, attrs: &[Attr<'_>]) -> (bool, bool) {
        if attrs.is_empty() {
            return (false, false);
        }
        for attr in attrs {
            if self.has_text_content_plain(&attr.value) {
                return (true, true);
            }
        }
        (true, false)
    }

    // --- text/value content rendering (mirrors write_json_text_content etc.) ---

    /// Mirrors `write_json_text_content` (no surrounding quotes).
    fn text_content_plain(&mut self, nodes: &[Node<'a>], skip_elements: bool) -> Result<()> {
        for node in nodes {
            self.core.check_size()?;
            match node {
                Node::Text(text) | Node::CData(text) => self.json_text_plain(text)?,
                Node::Value(value) => {
                    let mut sink = std::mem::take(&mut self.core.lits);
                    let res = self.core.vr.write_json_value_text(&mut sink, value);
                    self.core.lits = sink;
                    res?;
                }
                Node::CharRef(ch) => {
                    // In JSON, emit the resolved character (not `&#...;`). A surrogate isn't
                    // one: U+FFFD, as for an unpaired surrogate in text.
                    let ch = char::from_u32(u32::from(*ch)).unwrap_or(char::REPLACEMENT_CHARACTER);
                    let mut buf = [0_u8; 4];
                    let s = ch.encode_utf8(&mut buf);
                    self.json_escaped_str_plain(s)?;
                }
                Node::EntityRef(name) => match predefined_entity(name.as_str()) {
                    Some(s) => self.json_escaped_str_plain(s)?,
                    None => {
                        self.core.lits.push(b'&');
                        self.core.lits.extend_from_slice(name.as_str().as_bytes());
                        self.core.lits.push(b';');
                    }
                },
                Node::PITarget(_) | Node::PIData(_) => {}
                Node::Placeholder(_) => return Err(unresolved_placeholder()),
                Node::Element(_) => {
                    if skip_elements {
                        continue;
                    }
                    return Err(element_in_text());
                }
            }
        }
        Ok(())
    }

    /// Mirrors `try_write_as_number` / `try_write_as_number_skip_elements`.
    fn try_as_number_plain(&mut self, nodes: &[Node<'a>], skip_elements: bool) -> Result<bool> {
        let mut single: Option<&Node<'a>> = None;
        for node in nodes {
            match node {
                Node::Element(_) => {
                    if skip_elements {
                        continue;
                    }
                    return Ok(false);
                }
                Node::Text(t) | Node::CData(t) => {
                    if skip_elements {
                        if !t.is_empty() {
                            return Ok(false);
                        }
                    } else if single.is_some() || !t.is_empty() {
                        return Ok(false);
                    } else {
                        // Non-skip mode counts every node; an empty text node
                        // still occupies the single slot.
                        single = Some(node);
                    }
                }
                Node::Value(v) => {
                    if skip_elements && crate::model::ir::is_optional_empty(v) {
                        continue;
                    }
                    if single.is_some() {
                        return Ok(false);
                    }
                    single = Some(node);
                }
                Node::CharRef(_) | Node::EntityRef(_) => return Ok(false),
                Node::PITarget(_) | Node::PIData(_) => {
                    if !skip_elements && single.is_some() {
                        return Ok(false);
                    }
                    if !skip_elements {
                        single = Some(node);
                    }
                }
                Node::Placeholder(_) => {
                    if skip_elements {
                        return Err(unresolved_placeholder());
                    }
                    return Ok(false);
                }
            }
        }
        match single {
            Some(Node::Value(value)) => self.value_as_number_plain(value),
            _ => Ok(false),
        }
    }

    /// Mirrors `render_content_as_json_value`.
    fn content_as_json_value_plain(
        &mut self,
        nodes: &[Node<'a>],
        skip_elements: bool,
    ) -> Result<()> {
        if self.try_as_number_plain(nodes, skip_elements)? {
            return Ok(());
        }
        self.core.lits.push(b'"');
        self.text_content_plain(nodes, skip_elements)?;
        self.core.lits.push(b'"');
        Ok(())
    }

    // --- attributes ---

    /// Mirrors `render_attributes_object_body`.
    fn attrs_object_body_plain(&mut self, attrs: &[Attr<'a>]) -> Result<bool> {
        let mut wrote_any = false;
        let mut first = true;
        for attr in attrs {
            if !self.has_text_content_plain(&attr.value) {
                continue;
            }
            if !first {
                self.core.check_size()?;
                self.core.lits.push(b',');
            }
            first = false;
            wrote_any = true;
            write_json_key(&mut self.core.lits, attr.name.as_str().as_bytes(), 0);
            if self.try_as_number_plain(&attr.value, false)? {
                continue;
            }
            self.core.lits.push(b'"');
            self.text_content_plain(&attr.value, false)?;
            self.core.lits.push(b'"');
        }
        Ok(wrote_any)
    }

    /// Mirrors `render_attributes_object`.
    fn attrs_object_plain(&mut self, attrs: &[Attr<'a>]) -> Result<bool> {
        let (_has_any, has_text) = self.attr_flags_plain(attrs);
        if !has_text {
            return Ok(false);
        }
        self.core.lits.extend_from_slice(b"\"#attributes\":{");
        let wrote_any = self.attrs_object_body_plain(attrs)?;
        self.core.lits.push(b'}');
        Ok(wrote_any)
    }

    /// Mirrors `render_separate_attributes_for_element`. `has_text` is `attr_flags_plain`'s
    /// second flag for the element's attributes: whether there are any to write.
    fn render_separate_attrs_plain(
        &mut self,
        element: &Element<'a>,
        suffix: u32,
        has_text: bool,
    ) -> Result<bool> {
        if !has_text {
            return Ok(false);
        }
        write_member_stem(
            &mut self.core.lits,
            element.name.as_str().as_bytes(),
            suffix,
        );
        self.core.lits.extend_from_slice(b"_attributes\":{");
        let wrote_any = self.attrs_object_body_plain(&element.attrs)?;
        self.core.lits.push(b'}');
        Ok(wrote_any)
    }

    /// Write a child's attributes member, if present, and return whether
    /// the value key was written. An attribute-only child has no value key.
    fn separate_member_key_plain(
        &mut self,
        child: &Element<'a>,
        suffix: u32,
        attributes: bool,
    ) -> Result<bool> {
        if self.render_separate_attrs_plain(child, suffix, attributes)? {
            if Self::content_layout_plain(child) == (false, false) {
                return Ok(false);
            }
            self.core.lits.push(b',');
        }
        self.key_with_suffix_plain(child.name.as_str(), suffix);
        Ok(true)
    }

    /// `render_separate_attrs_plain`, finding out whether `element` has attributes to write.
    fn separate_attrs_plain(&mut self, element: &Element<'a>, suffix: u32) -> Result<bool> {
        let has_text = self.attr_flags_plain(&element.attrs).1;
        self.render_separate_attrs_plain(element, suffix, has_text)
    }

    // --- element values ---

    /// Mirrors `try_write_leaf_value`.
    fn try_leaf_value_plain(
        &mut self,
        element: &Element<'a>,
        empty_as_string: bool,
    ) -> Result<bool> {
        if element.has_element_child || element.children.len() != 1 {
            return Ok(false);
        }
        let empty: &[u8] = if empty_as_string { b"\"\"" } else { b"null" };
        match &element.children[0] {
            Node::Text(text) => {
                if text.is_empty() {
                    self.core.lits.extend_from_slice(empty);
                } else {
                    self.core.lits.push(b'"');
                    self.json_text_plain(text)?;
                    self.core.lits.push(b'"');
                }
                Ok(true)
            }
            Node::Value(value) => {
                if crate::model::ir::is_optional_empty(value) {
                    self.core.lits.extend_from_slice(empty);
                    return Ok(true);
                }
                if self.value_as_number_plain(value)? {
                    return Ok(true);
                }
                self.core.lits.push(b'"');
                let mut sink = std::mem::take(&mut self.core.lits);
                let res = self.core.vr.write_json_value_text(&mut sink, value);
                self.core.lits = sink;
                res?;
                self.core.lits.push(b'"');
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Write an element's JSON value (after its key).
    ///
    /// `omit_attributes` ignores element attributes (`<Data>` in flattened form or
    /// `--separate-json-attributes`); `empty_as_string` emits `""` instead of `null` when empty.
    fn write_element_value_with(
        &mut self,
        element: &Element<'a>,
        child_is_container: bool,
        omit_attributes: bool,
        empty_as_string: bool,
    ) -> Result<()> {
        if (omit_attributes || element.attrs.is_empty())
            && self.try_leaf_value_plain(element, empty_as_string)?
        {
            return Ok(());
        }
        let (has_text, has_element_child) = Self::content_layout_plain(element);
        let has_attrs_text = !omit_attributes && self.attr_flags_plain(&element.attrs).1;

        if !has_element_child && !has_text && !has_attrs_text {
            self.core
                .lits
                .extend_from_slice(if empty_as_string { b"\"\"" } else { b"null" });
            Ok(())
        } else if !has_element_child && !has_attrs_text {
            self.content_as_json_value_plain(&element.children, false)
        } else {
            self.element_body_plain(element, child_is_container, omit_attributes, has_text)
        }
    }

    /// Mirrors `render_data_element_value` (`""` for the empty case).
    fn data_element_value_plain(&mut self, element: &Element<'a>) -> Result<()> {
        self.write_element_value_with(element, false, true, true)
    }

    /// Mirrors `write_element_body_json` (materialized: no array expansion). Each level of a deep
    /// tree keeps this frame on the stack, and a debug build's 2 MiB thread holds 512 levels only
    /// while it stays small, so it makes only the calls that recurse: `body_start_plain` and
    /// `member_key_plain` write the rest.
    fn element_body_plain(
        &mut self,
        element: &Element<'a>,
        in_data_container: bool,
        omit_attributes: bool,
        has_text: bool,
    ) -> Result<()> {
        let mut body =
            self.body_start_plain(element, in_data_container, omit_attributes, has_text)?;
        let mut children = &element.children[..];
        while let [node, following @ ..] = children {
            children = following;
            let Node::Element(id) = node else { continue };
            let child = self.element_ref(*id);
            let member = self.member_key_plain(child, following, &mut body)?;
            self.member_value_plain(element, child, following, member)?;
        }
        self.keys.close(body.outer_keys);
        self.core.lits.push(b'}');
        self.depth -= 1;
        Ok(())
    }

    /// Opens an element's object and writes its attributes and text, for `element_body_plain`.
    fn body_start_plain(
        &mut self,
        element: &Element<'a>,
        in_data_container: bool,
        omit_attributes: bool,
        has_text: bool,
    ) -> Result<BodyPlain<'t>> {
        // A materialized tree nests values' elements where they are used.
        if self.depth >= MAX_RENDER_DEPTH
            && element
                .children
                .iter()
                .any(|n| matches!(n, Node::Element(_)))
        {
            return Err(nested_too_deeply());
        }
        self.depth += 1;

        // Flatten detection: one non-empty `Data[@Name]` selects named form.
        let mut should_flatten_named_data = false;
        if in_data_container {
            for node in &element.children {
                let Node::Element(id) = node else { continue };
                let child = self.element_ref(*id);
                if !is_data_element_name(child.name.as_str()) {
                    continue;
                }
                let Some(name_nodes) = child
                    .attrs
                    .iter()
                    .find(|a| a.name.as_str() == "Name")
                    .map(|a| &a.value)
                else {
                    continue;
                };
                if self.has_text_content_plain(name_nodes) {
                    should_flatten_named_data = true;
                    break;
                }
            }
        }

        self.core.lits.push(b'{');
        let mut wrote_any = false;
        let outer_keys = self.keys.open();
        // A `Data` can be named anything, these keys too. No element can.
        let data_keys = should_flatten_named_data && self.data_names;

        if !omit_attributes
            && !element.attrs.is_empty()
            && self.attrs_object_plain(&element.attrs)?
        {
            wrote_any = true;
            if data_keys {
                self.keys.reserve(b"#attributes");
            }
        }

        if has_text {
            if wrote_any {
                self.core.lits.push(b',');
            }
            wrote_any = true;
            if data_keys {
                self.keys.reserve(b"#text");
            }
            self.core.lits.extend_from_slice(b"\"#text\":");
            self.content_as_json_value_plain(&element.children, true)?;
        }

        let positional_data_count = if in_data_container && !should_flatten_named_data {
            element
                .children
                .iter()
                .filter(|n| {
                    matches!(n, Node::Element(id)
                        if is_data_element_name(self.element_ref(*id).name.as_str()))
                })
                .count()
        } else {
            0
        };
        Ok(BodyPlain {
            in_data_container,
            should_flatten_named_data,
            positional_data_count,
            positional_data_emitted: false,
            wrote_any,
            outer_keys,
            skip: 0,
        })
    }

    /// Writes what comes before a child element's value in `element_body_plain`'s object: the
    /// comma and key, and in separate-attributes mode its attributes' member.
    fn member_key_plain(
        &mut self,
        child: &'t Element<'a>,
        following: &[Node<'a>],
        body: &mut BodyPlain<'t>,
    ) -> Result<MemberPlain> {
        self.core.visit(child)?;
        if body.skip > 0 {
            body.skip -= 1;
            return Ok(MemberPlain::None);
        }

        if body.in_data_container && is_data_element_name(child.name.as_str()) {
            if !body.should_flatten_named_data {
                if body.positional_data_emitted || body.positional_data_count == 0 {
                    return Ok(MemberPlain::None);
                }
                if body.wrote_any {
                    self.core.lits.push(b',');
                }
                body.wrote_any = true;
                body.positional_data_emitted = true;
                self.core.lits.extend_from_slice(b"\"Data\":{\"#text\":");
                return Ok(MemberPlain::PositionalData(body.positional_data_count));
            }
            match self.named_data_plain(child) {
                NamedData::Nothing => return Ok(MemberPlain::None),
                NamedData::Named(name) => {
                    if body.wrote_any {
                        self.core.lits.push(b',');
                    }
                    body.wrote_any = true;
                    let run = if self.data_names {
                        self.data_run(name, following)
                    } else {
                        1
                    };
                    body.skip = run - 1;
                    self.data_key_plain(name)?;
                    return Ok(MemberPlain::Data { run });
                }
                // A member as any other element is.
                NamedData::Element => {}
            }
        }

        // Normal child member with `_N` suffixing.
        let cname = child.name.as_str();
        // In separate-attributes mode an element with attributes is two members.
        let attributes =
            self.separate && !child.attrs.is_empty() && self.attr_flags_plain(&child.attrs).1;
        let suffix = self.keys.suffix(cname.as_bytes(), attributes);

        if body.wrote_any {
            self.core.lits.push(b',');
        }
        body.wrote_any = true;

        let container = is_data_container_name(cname);
        if self.separate {
            if !self.separate_member_key_plain(child, suffix, attributes)? {
                return Ok(MemberPlain::None);
            }
            Ok(MemberPlain::ElementNoAttrs { container })
        } else {
            self.key_with_suffix_plain(cname, suffix);
            Ok(MemberPlain::Element { container })
        }
    }

    /// Writes the value of a member whose key `member_key_plain` wrote.
    fn member_value_plain(
        &mut self,
        element: &Element<'a>,
        child: &Element<'a>,
        following: &[Node<'a>],
        member: MemberPlain,
    ) -> Result<()> {
        match member {
            MemberPlain::None => Ok(()),
            MemberPlain::Data { run: 1 } => self.data_element_value_plain(child),
            MemberPlain::Data { run } => self.data_run_plain(child, following, run),
            MemberPlain::PositionalData(count) => self.positional_data_plain(element, child, count),
            MemberPlain::Element { container } => {
                self.write_element_value_with(child, container, false, false)
            }
            MemberPlain::ElementNoAttrs { container } => {
                self.write_element_value_with(child, container, true, false)
            }
        }
    }

    /// A run of `run` named `Data` elements, `first` and the next of `following`: their values
    /// in an array.
    fn data_run_plain(
        &mut self,
        first: &Element<'a>,
        following: &[Node<'a>],
        run: usize,
    ) -> Result<()> {
        self.core.lits.push(b'[');
        self.data_element_value_plain(first)?;
        let rest = following.iter().filter_map(|node| match node {
            Node::Element(id) => Some(*id),
            _ => None,
        });
        for id in rest.take(run - 1) {
            self.core.check_size()?;
            self.core.lits.push(b',');
            let element = self.element_ref(id);
            self.data_element_value_plain(element)?;
        }
        self.core.lits.push(b']');
        Ok(())
    }

    /// The `Data` children of a container in the positional form, from the first one, `first`:
    /// its value, or all of theirs in an array, then the end of their `{"#text":…}`.
    fn positional_data_plain(
        &mut self,
        element: &Element<'a>,
        first: &Element<'a>,
        count: usize,
    ) -> Result<()> {
        if count == 1 {
            self.data_element_value_plain(first)?;
        } else {
            self.core.lits.push(b'[');
            let mut first = true;
            for node in &element.children {
                let Node::Element(id) = node else { continue };
                self.core.check_size()?;
                let candidate = self.element_ref(*id);
                if !is_data_element_name(candidate.name.as_str()) {
                    continue;
                }
                if !first {
                    self.core.lits.push(b',');
                }
                first = false;
                self.data_element_value_plain(candidate)?;
            }
            self.core.lits.push(b']');
        }
        self.core.lits.push(b'}');
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ir::{IrVec, Name};

    /// The open objects share one list of names, and each numbers only its own, also past the
    /// names the list holds for one.
    #[test]
    fn an_object_numbers_its_keys_apart_from_the_ones_in_and_around_it() {
        let names: Vec<String> = (0..40).map(|i| format!("Name{i}x")).collect();
        let bump = Bump::new();
        let mut keys = Keys::new_in(&bump);
        for name in &names {
            assert_eq!(keys.suffix(name.as_bytes(), false), 0);
        }
        let outer = keys.open();
        for number in 0..2 {
            for name in &names {
                assert_eq!(keys.suffix(name.as_bytes(), false), number);
            }
        }
        let middle = keys.open();
        // The keys of this one are kept, by their hashes.
        keys.reserve(b"#text");
        for name in &names {
            assert_eq!(keys.suffix(name.as_bytes(), false), 0);
        }
        assert!(keys.kept.is_some());
        keys.close(middle);
        for name in &names {
            assert_eq!(keys.suffix(name.as_bytes(), false), 2);
        }
        keys.close(outer);
        for name in &names {
            assert_eq!(keys.suffix(name.as_bytes(), false), 1);
        }
        assert!(keys.kept.is_none() && keys.names.list.len() == 16);
    }

    #[test]
    fn chunk_remains_send() {
        fn assert_send<T: Send>() {}
        assert_send::<EvtxChunk<'static>>();
    }

    /// `LitRange::write` appends exactly what `extend_from_slice` does, on either side of its
    /// 32-byte fast copy, and never reallocates when `out` has room for the wanted bytes.
    #[test]
    fn lit_range_write_matches_extend_from_slice() {
        // Every range around the 32-byte threshold, including those at
        // the end of the source. A following write must see only the range.
        let lits: Vec<u8> = (0..=65).map(|i| i ^ 0xa5).collect();
        for start in 0..=lits.len() {
            for end in start..=lits.len() {
                for spare in [0, 1, 16, 31, 32, 33, 64, 100, end - start] {
                    for prefix in [&b""[..], b"<a>"] {
                        let mut out = Vec::with_capacity(prefix.len() + spare);
                        out.extend_from_slice(prefix);
                        let mut expected = prefix.to_vec();
                        for (a, b) in [(start, end), (end, lits.len())] {
                            let (ptr, cap) = (out.as_ptr(), out.capacity());
                            LitRange(a as u32, b as u32).write(&lits, &mut out);
                            expected.extend_from_slice(&lits[a..b]);
                            assert_eq!(out, expected, "{a}..{b} with capacity {cap}");
                            if expected.len() <= cap {
                                assert_eq!((out.as_ptr(), out.capacity()), (ptr, cap));
                            }
                        }
                    }
                }
            }
        }
    }

    fn binxml_placeholder(id: u16) -> Node<'static> {
        Node::Placeholder(Placeholder { id, optional: true })
    }

    #[test]
    fn json_compiler_bails_on_multiple_dynamic_child_slots() {
        let bump = Bump::new();
        let mut arena = IrArena::new_in(&bump);

        let static_child = arena.new_node(Element::new_in(Name::new("Static"), &bump));

        let mut root = Element::new_in(Name::new("Parent"), &bump);
        root.push_child(Node::Element(static_child));
        root.push_child(binxml_placeholder(0));
        root.push_child(binxml_placeholder(1));
        let root = arena.new_node(root);

        let tree = IrTree::new(arena, root);
        let mut budget = MAX_CHUNK_PROGRAMS;

        assert!(
            compile_json_template(&tree, false, true, &ParserSettings::default(), &mut budget)
                .is_none(),
            "multiple dynamic child slots need runtime name-suffix state; use the materialized path"
        );
    }

    /// A program's size counts what it keeps, which has no spare capacity, and compiling it
    /// charges the chunk that much.
    #[test]
    fn programs_charge_what_they_keep() {
        use std::mem::{size_of, size_of_val};

        let name = "N".repeat(1000);
        let bump = Bump::new();
        let mut arena = IrArena::new_in(&bump);
        let mut root = Element::new_in(Name::new(&name), &bump);
        root.push_child(binxml_placeholder(0));
        let root = arena.new_node(root);
        let tree = IrTree::new(arena, root);
        let settings = ParserSettings::default();

        let mut budget = MAX_CHUNK_PROGRAMS;
        let xml = compile_xml_template(&tree, false, 0, true, &settings, &mut budget).unwrap();
        let kept = size_of::<XmlProgram>()
            + size_of_val(xml.lits.as_slice())
            + size_of_val(xml.ops.as_slice())
            + size_of_val(xml.slots.entries.as_slice());
        assert_eq!((xml.size(), budget), (kept, MAX_CHUNK_PROGRAMS - kept));

        let mut budget = MAX_CHUNK_PROGRAMS;
        let json = compile_json_template(&tree, false, true, &settings, &mut budget).unwrap();
        let kept = size_of::<JsonProgram>()
            + size_of_val(json.lits.as_slice())
            + size_of_val(json.ops.as_slice())
            + size_of_val(json.parts.as_slice())
            + size_of_val(json.slots.entries.as_slice());
        assert_eq!((json.size(), budget), (kept, MAX_CHUNK_PROGRAMS - kept));
    }

    /// Programs compile in buffers that the thread keeps: nothing of one program, or of a
    /// template that doesn't compile, gets into the next, and a large one's memory is freed.
    #[test]
    fn a_program_is_the_same_whatever_compiled_before_it() {
        /// The bytes that the thread keeps for the literals of the next program.
        fn kept_lits<Op: CompiledOp>() -> usize {
            Op::buffers().with(|kept| {
                let buffers = kept.take();
                let size = heap_size(&buffers.lits);
                kept.set(buffers);
                size
            })
        }

        let bump = Bump::new();
        // `<Parent a="%1"><Static/>%0…</Parent>`, with a name of `name_len` bytes.
        let tree = |name_len: usize, holes: u16| {
            let name = bump.alloc_str(&"N".repeat(name_len));
            let mut arena = IrArena::new_in(&bump);
            let static_child = arena.new_node(Element::new_in(Name::new("Static"), &bump));
            let mut leaf = Element::new_in(Name::new(name), &bump);
            let mut value = IrVec::new_in(&bump);
            value.push(binxml_placeholder(100));
            leaf.attrs.push(Attr {
                name: Name::new("a"),
                value,
            });
            leaf.push_child(binxml_placeholder(101));
            let leaf = arena.new_node(leaf);
            let mut root = Element::new_in(Name::new("Parent"), &bump);
            root.push_child(Node::Element(static_child));
            root.push_child(Node::Element(leaf));
            for id in 0..holes {
                root.push_child(binxml_placeholder(id));
            }
            let root = arena.new_node(root);
            IrTree::new(arena, root)
        };
        let settings = ParserSettings::default();
        let compile = |tree: &IrTree<'_>| {
            let mut budget = MAX_CHUNK_PROGRAMS;
            let xml = compile_xml_template(tree, false, 0, true, &settings, &mut budget)
                .map(|p| format!("{:?}{:?}{:?}{:?}", p.lits, p.ops, p.slots, p.root_name()));
            let json = compile_json_template(tree, false, true, &settings, &mut budget).map(|p| {
                let slots = format!("{:?}{:?}", p.slots, p.root_name());
                format!("{:?}{:?}{:?}{slots}", p.lits, p.ops, p.parts)
            });
            (xml, json, budget)
        };

        let small = tree(4, 1);
        let first = compile(&small);
        assert!(first.0.is_some() && first.1.is_some());
        // The thread keeps what they compiled in for the next.
        assert!(kept_lits::<XOp>() > 0);
        assert!(kept_lits::<JOp>() > 0);
        // Too large to compile, and a shape that JSON gives up on part way through.
        assert!(compile(&tree(MAX_PROGRAM_SIZE, 1)).0.is_none());
        assert!(compile(&tree(4, 2)).1.is_none());
        assert!(compile(&tree(MAX_KEPT_BUFFER, 1)).1.is_some());
        assert!(kept_lits::<XOp>() <= MAX_KEPT_BUFFER);
        assert!(kept_lits::<JOp>() <= MAX_KEPT_BUFFER);
        assert_eq!(compile(&small), first);
    }

    /// The store counts an entry once, with its key and value, and stops taking entries when
    /// full.
    #[test]
    fn the_store_stops_at_its_cap() {
        let store = ProgramStore::default();
        let map = std::sync::RwLock::new(AHashMap::default());
        store.insert(&map, 0u32, (), 1);
        store.insert(&map, 0u32, (), 1);
        let entry = std::mem::size_of::<(u32, ())>() + 1;
        assert!(store.reserve(MAX_STORED_PROGRAMS - entry - 1));
        assert!(!store.reserve(2));
        assert!(store.reserve(1));
        assert!(!store.reserve(1));
        assert!(!store.reserve(usize::MAX));
        store.insert(&map, 1u32, (), 0);
        assert_eq!(map.read().unwrap().len(), 1);
    }

    /// Embedded BinXML names elements the body's name walk does not see, so
    /// such a body must not be shared across chunks.
    #[test]
    fn name_refs_reject_embedded_binxml() {
        // Value token, BinXml type, 1-byte payload (EOF); then EOF.
        let body = [0x05, 0x21, 0x01, 0x00, 0x00, 0x00];
        let bump = bumpalo::Bump::new();
        let src = Stream {
            data: &body,
            chunk: None,
            ansi_codec: encoding_rs::WINDOWS_1252,
            bump: &bump,
        };
        let mut walk = NameWalk(Vec::new());
        assert!(walk_tokens(src, 0, body.len(), true, &mut walk).is_err());
    }

    /// Name offsets are absolute, so the same body bytes at another offset
    /// share a key only if no name moves into or out of the body.
    #[test]
    fn name_refs_key_rejects_moved_bodies() {
        // One string-table entry at 30: link, length 1, "A".
        let mut data = [0u8; 40];
        data[36] = 1;
        data[38] = b'A';
        let hasher = ahash::RandomState::new();
        let start = 100 + TEMPLATE_DEFINITION_HEADER_SIZE;
        let refs = |inside| NameRefs {
            body: start..start + 16,
            inside,
            outside: [30].into(),
        };
        let at_100 = refs(false).key(&data, 100, &hasher);
        assert!(matches!(at_100, Some((_, None))));
        assert!(matches!(
            refs(true).key(&data, 100, &hasher),
            Some((_, Some(100)))
        ));
        // Moved, nothing crosses the body boundary: same key.
        assert_eq!(refs(false).key(&data, 200, &hasher), at_100);
        // A name was inside the old body.
        assert_eq!(refs(true).key(&data, 200, &hasher), None);
        // The outside name lands inside the moved body (24..40).
        assert_eq!(refs(false).key(&data, 0, &hasher), None);
    }

    #[test]
    fn a_prefix_keeps_the_slots_its_descriptors_check_and_moves_them() {
        use value_ty::*;
        for ty in [SID, ANSI_STRING, STR_ARRAY, BIN_XML] {
            assert!(!TY_CLASS[usize::from(ty)].checked_by_descriptor(), "{ty}");
        }
        let slot = |len, ty| RawSlot {
            off: 0,
            len,
            ty,
            nested: NO_NESTED,
            aux: NO_AUX,
        };
        let first = &[
            [4, 0, UINT32, 0],
            [2, 0, UTF16_STRING, 0],
            [12, 0, SID, 0],
            [8, 0, UINT64, 0],
        ];
        let mut pf = Preflight {
            slots: vec![
                slot(4, UINT32),
                slot(2, UTF16_STRING),
                slot(12, SID),
                slot(8, UINT64),
            ],
            ..Preflight::default()
        };
        pf.remember_prefix(first);
        // The SID reads its payload, so the prefix stops before it.
        assert_eq!(pf.prefix, &first[..2]);

        // The same leading descriptors: their slots point at the new values.
        let mut off = 100;
        pf.begin_record(
            &[[4, 0, UINT32, 0], [2, 0, UTF16_STRING, 0], [0, 0, NULL, 0]],
            &mut off,
        );
        assert_eq!(off, 106);
        let slots: Vec<_> = pf.slots.iter().map(|s| (s.off, s.len, s.ty)).collect();
        assert_eq!(slots, [(100, 4, UINT32), (104, 2, UTF16_STRING)]);

        // A different width starts over.
        let mut off = 100;
        pf.begin_record(&[[8, 0, UINT32, 0], [2, 0, UTF16_STRING, 0]], &mut off);
        assert!(pf.prefix.is_empty() && pf.slots.is_empty());
        assert_eq!(off, 100);
    }

    /// Only UTF-16 strings beyond the formatter's short path use the text cache.
    #[test]
    fn raw_values_write_long_strings_through_the_text_cache() {
        use super::text::utf16_str;
        use value_ty::*;

        let mut data = Vec::new();
        let mut slots = Vec::new();
        for (ty, bytes) in [
            (UTF16_STRING, utf16_str("abcdefgh")),
            (UTF16_STRING, utf16_str("abcd<f\"h")),
            (UTF16_STRING, utf16_str("abcdefghi")),
            (UTF16_STRING, utf16_str("a<c\0defghi")),
            (UINT32, 7u32.to_le_bytes().to_vec()),
        ] {
            slots.push(RawSlot {
                off: data.len() as u32,
                len: bytes.len() as u16,
                ty,
                nested: NO_NESTED,
                aux: NO_AUX,
            });
            data.extend_from_slice(&bytes);
        }
        let pf = Preflight {
            slots,
            ..Preflight::default()
        };
        let plan = RefCell::new(Plan::default());
        let values = RawValues {
            pf: &pf,
            data: &data,
            budget: Budget::new(0),
            plan: &plan,
            recording: Cell::new(false),
        };
        let mut vr = ValueRenderer::new();
        for mode in StringEscapeMode::ALL {
            for round in 0..2 {
                for s in &pf.slots {
                    let before = pf.text.misses();
                    let (mut out, mut expected) = (Vec::new(), Vec::new());
                    values.write(s, &mut vr, &mut out, mode).unwrap();
                    vr.write_raw_value_text(&mut expected, s.ty, s.bytes(&data), None, mode)
                        .unwrap();
                    assert_eq!(out, expected, "{mode:?}");
                    let misses = pf.text.misses();
                    if s.ty != UTF16_STRING || usize::from(s.len) <= SHORT_ASCII_BYTES {
                        assert_eq!(misses, before, "the cache is not looked up");
                    } else if round == 1 {
                        assert_eq!(misses, 0, "a repeat hits");
                    } else {
                        assert_eq!(misses, before + 1);
                    }
                }
            }
        }
    }

    const PREFIX: &[u8] = b"earlier output";

    /// The first chunk of `samples/{sample}`.
    fn first_chunk(sample: &str) -> crate::evtx_chunk::EvtxChunkData {
        let path = format!("{}/samples/{sample}", env!("CARGO_MANIFEST_DIR"));
        let mut file = std::fs::File::open(path).unwrap();
        let data = crate::evtx_parser::read_chunk_bytes(&mut file, 0).unwrap();
        crate::evtx_chunk::EvtxChunkData::new(data, false).unwrap()
    }

    /// Render the first record from its bytes as the record iterators do.
    /// Return whether it rendered, the remaining nodes and the full output.
    fn cached_output<'a>(
        chunk: &'a EvtxChunk<'a>,
        json: bool,
        nodes: usize,
    ) -> (bool, usize, Vec<u8>) {
        let raw = chunk.iter_raw().next().unwrap().unwrap();
        let chunk_budget = ChunkBudget::default();
        let caches = &mut chunk.render_caches.borrow_mut();
        let programs = caches.xml.programs.len() + caches.json.programs.len();
        let (mut out, mut left) = (PREFIX.to_vec(), 0);
        let rendered = chunk_budget
            .render(nodes, &mut out, |budget, out| {
                let mut renderer = CompiledRenderer::default();
                let rendered =
                    try_render_cached(&raw, chunk, caches, json, &mut renderer, budget, out);
                left = budget.nodes.get();
                rendered
            })
            .unwrap();
        assert_eq!(MAX_CHUNK_NODES - chunk_budget.nodes.get(), nodes - left);
        let after = caches.xml.programs.len() + caches.json.programs.len();
        assert_eq!(after, programs, "the direct path compiles nothing");
        if !rendered {
            assert_eq!(left, nodes);
            assert_eq!(out, PREFIX);
            assert_eq!(chunk_budget.out.get(), MAX_CHUNK_OUTPUT);
        }
        (rendered, left, out)
    }

    #[test]
    fn cached_records_reuse_decoded_programs_and_miss_for_free() {
        let mut data = first_chunk("security.evtx");
        let mut chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        for json in [false, true] {
            assert!(!cached_output(&chunk, json, MAX_RENDER_NODES).0);
            let record = chunk.iter().next().unwrap().unwrap();
            let decoded = record.render_bytes(json).unwrap().data;
            // Rendering the decoded record filled the cache. A hit in the
            // default format costs no nodes.
            let (rendered, left, out) = cached_output(&chunk, json, MAX_RENDER_NODES);
            assert!(rendered);
            assert_eq!(left, MAX_RENDER_NODES);
            assert_eq!(out, [PREFIX, &decoded].concat());
        }
    }

    /// Compare the three ways to run a separate-attributes program with
    /// building the tree, including a rollback during a nested charge.
    #[test]
    fn separate_attribute_programs_charge_what_building_the_tree_does() {
        use crate::binxml::ir::{RecordContent, build_tree_from_binxml_bytes_direct};

        let mut data = first_chunk("security.evtx");
        let settings = ParserSettings::default().separate_json_attributes(true);
        let mut chunk = data.parse(Arc::new(settings)).unwrap();
        let record = chunk.iter().next().unwrap().unwrap();
        let chunk = record.chunk;
        let raw = chunk.iter_raw().next().unwrap().unwrap();
        let RecordContent::Template(content) = &record.content else {
            panic!("a template record");
        };
        // An outer template and a nested one, so that a budget can fail between their charges.
        assert_eq!(content.nested.len(), 1);

        // What building the tree charges, and what its walk renders.
        let tree_budget = ChunkBudget::default();
        let tree_json = record
            .with_tree(&tree_budget, |tree| {
                let (budget, mut out) = (Budget::new(0), PREFIX.to_vec());
                crate::evtx_record::render_tree(tree, &chunk.settings, true, &budget, &mut out)
                    .unwrap();
                assert_eq!(
                    budget.nodes.get(),
                    MAX_RENDER_NODES,
                    "the walk itself is free"
                );
                out
            })
            .unwrap();
        let cost = MAX_CHUNK_NODES - tree_budget.nodes.get();
        let budget = |nodes| Budget {
            nodes: Cell::new(nodes),
            ..Budget::new(0)
        };
        let too_many = Err(too_many_nodes().to_string());

        let cached = |nodes| cached_output(chunk, true, nodes);
        assert!(!cached(MAX_RENDER_NODES).0, "nothing compiled yet");

        // A decoded record.
        let decoded = |nodes| {
            let (budget, mut out) = (budget(nodes), PREFIX.to_vec());
            let caches = &mut chunk.render_caches.borrow_mut();
            let rendered =
                try_render_validated(content, chunk, caches, true, &budget, &mut out).unwrap();
            let left = budget.nodes.get();
            let fallback = (!rendered).then(|| {
                content
                    .materialize(&chunk.arena, &budget)
                    .map(drop)
                    .map_err(|err| err.to_string())
            });
            (rendered, left, out, fallback)
        };
        assert_eq!(
            decoded(MAX_RENDER_NODES),
            (true, MAX_RENDER_NODES - cost, tree_json.clone(), None)
        );
        {
            let caches = chunk.render_caches.borrow();
            let programs = &caches.json.programs;
            assert_eq!(programs.len(), 2);
            assert!(programs.iter().all(|program| program.separate_attributes()));
        }
        assert_eq!(decoded(cost), (true, 0, tree_json.clone(), None));
        // A node short, the nested template's charge fails after the outer one's, and after
        // output: both roll back, and building the tree then fails from the same budget.
        let short = (false, cost - 1, PREFIX.to_vec(), Some(too_many.clone()));
        assert_eq!(decoded(cost - 1), short);

        // The same from the record's bytes.
        assert_eq!(cached(cost), (true, 0, tree_json.clone()));
        assert_eq!(
            cached(MAX_RENDER_NODES),
            (true, MAX_RENDER_NODES - cost, tree_json.clone())
        );
        assert_eq!(cached(cost - 1), (false, cost - 1, PREFIX.to_vec()));

        // The chunk renderer, with a template cache, falls back to building the tree from the
        // record's bytes, which charges the same.
        let lone = budget(MAX_RENDER_NODES);
        let mut cache = IrTemplateCache::with_capacity(0, &chunk.arena);
        build_tree_from_binxml_bytes_direct(raw.bytes, chunk, &mut cache, &lone).unwrap();
        assert_eq!(MAX_RENDER_NODES - lone.nodes.get(), cost);
        let chunk_lane = |nodes| {
            let (budget, mut out) = (budget(nodes), PREFIX.to_vec());
            let mut cache = IrTemplateCache::with_capacity(0, &chunk.arena);
            let mut progs = ProgramCache::<JsonProgram>::default();
            let mut renderer = CompiledRenderer::default();
            let cache_ref = Some(&mut cache);
            let rendered = try_render_compiled(
                &raw,
                chunk,
                cache_ref,
                &mut progs,
                &mut renderer,
                &budget,
                &mut out,
            )
            .unwrap();
            let left = budget.nodes.get();
            let fallback = (!rendered).then(|| {
                build_tree_from_binxml_bytes_direct(raw.bytes, chunk, &mut cache, &budget)
                    .map(drop)
                    .map_err(|err| err.to_string())
            });
            (rendered, left, out, fallback)
        };
        assert_eq!(chunk_lane(cost), (true, 0, tree_json, None));
        assert_eq!(chunk_lane(cost - 1), short);
    }

    /// The records of `chunk` that `steps` names, by index and format, rendered from their
    /// bytes as the chunk renderer renders them: with programs, plans and preflight scratch that
    /// every step shares, or with new ones for each step, which never use a plan.
    fn render_steps<'a>(
        chunk: &'a EvtxChunk<'a>,
        steps: &[(usize, bool)],
        shared: bool,
    ) -> Vec<(std::result::Result<bool, String>, Vec<u8>)> {
        let raws: Vec<_> = chunk.iter_raw().map(Result::unwrap).collect();
        let mut cache = IrTemplateCache::with_capacity(0, &chunk.arena);
        let (mut xml, mut json) = (XmlProgramCache::default(), JsonProgramCache::default());
        let mut renderer = CompiledRenderer::default();
        let mut results = Vec::new();
        for &(i, as_json) in steps {
            if !shared {
                (xml, json, renderer) = Default::default();
            }
            let mut out = PREFIX.to_vec();
            let budget = Budget::new(out.len());
            let (raw, cache) = (&raws[i], Some(&mut cache));
            let rendered = if as_json {
                try_render_compiled(
                    raw,
                    chunk,
                    cache,
                    &mut json,
                    &mut renderer,
                    &budget,
                    &mut out,
                )
            } else {
                try_render_compiled(
                    raw,
                    chunk,
                    cache,
                    &mut xml,
                    &mut renderer,
                    &budget,
                    &mut out,
                )
            };
            results.push((rendered.map_err(|err| err.to_string()), out));
        }
        results
    }

    /// `security.evtx` has strings before the payload, unlike `security_big_sample.evtx`, whose
    /// values there are fixed-width.
    #[test]
    fn records_with_strings_before_the_payload_run_the_whole_program() {
        let mut data = first_chunk("security.evtx");
        let chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        let steps = [
            (0, false),
            (1, false),
            (2, false),
            (0, true),
            (1, true),
            (2, true),
        ];
        let before = prefix::REPLAYS.with(Cell::get);
        let shared = render_steps(&chunk, &steps, true);
        assert_eq!(before, prefix::REPLAYS.with(Cell::get));
        assert!(shared.iter().all(|(r, _)| *r == Ok(true)));
        assert_eq!(shared, render_steps(&chunk, &steps, false));
    }

    /// The first chunk of `security_big_sample.evtx` with each record's values changed by `patch`, given
    /// the record's index, the slots of its outer instance and the chunk's bytes.
    fn patched_security_chunk(
        patch: fn(usize, &[RawSlot], &mut [u8]),
    ) -> crate::evtx_chunk::EvtxChunkData {
        let mut data = first_chunk("security_big_sample.evtx");
        let mut slots = Vec::new();
        {
            let chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
            let mut cache = IrTemplateCache::with_capacity(0, &chunk.arena);
            let mut progs = XmlProgramCache::default();
            let mut renderer = CompiledRenderer::default();
            for raw in chunk.iter_raw() {
                let raw = raw.unwrap();
                let budget = Budget::new(0);
                let rendered = try_render_compiled(
                    &raw,
                    &chunk,
                    Some(&mut cache),
                    &mut progs,
                    &mut renderer,
                    &budget,
                    &mut Vec::new(),
                );
                let pf = &renderer.preflight;
                slots
                    .push(matches!(rendered, Ok(true)).then(|| pf.slots[..pf.root.len()].to_vec()));
            }
        }
        let mut bytes = std::mem::take(&mut data.data);
        for (i, slots) in slots.iter().enumerate() {
            if let Some(slots) = slots {
                patch(i, slots, &mut bytes);
            }
        }
        crate::evtx_chunk::EvtxChunkData::new(bytes, false).unwrap()
    }

    /// Where the type of value `j` is in the descriptors before `slots`, which is not empty.
    fn type_byte(slots: &[RawSlot], j: usize) -> usize {
        slots[0].off as usize - 4 * slots.len() + 4 * j + 2
    }

    /// Integer values that stay, change at the same length or change length from one record to
    /// the next. Some records change a descriptor: an integer's type at the same width, an
    /// integer to NULL, or the payload to binary data, which isn't an element.
    fn vary_values(i: usize, slots: &[RawSlot], bytes: &mut [u8]) {
        use value_ty::*;
        let Some((_, values)) = slots.split_last() else {
            return;
        };
        let type_at = |j| type_byte(slots, j);
        let mut retyped = false;
        for (j, s) in values.iter().enumerate() {
            if !matches!(s.ty, INT8..=UINT64 | HEX_INT32 | HEX_INT64) {
                continue;
            }
            let v: u64 = match (i / 2 + j) % 4 {
                0 => continue,
                1 => 0,
                2 => u64::MAX,
                _ => i as u64 * 7919,
            };
            let at = s.off as usize..s.off as usize + usize::from(s.len);
            bytes[at].copy_from_slice(&v.to_le_bytes()[..usize::from(s.len)]);
            if !retyped && i % 5 == 4 && matches!(s.ty, UINT32 | UINT64) {
                bytes[type_at(j)] = if s.ty == UINT32 { HEX_INT32 } else { HEX_INT64 };
                retyped = true;
            } else if !retyped && i % 11 == 10 {
                bytes[type_at(j)] = NULL;
                retyped = true;
            }
        }
        if i % 7 == 6 {
            bytes[type_at(values.len())] = BINARY;
        }
    }

    /// A record whose start matches the record before renders as it does on its own, in every
    /// format, through one program cache per format or both through one renderer, and with
    /// values that stay, change, change length or change type, and payloads that stop being
    /// elements.
    #[test]
    fn records_render_from_the_previous_records_start_as_they_do_on_their_own() {
        let settings: [fn() -> ParserSettings; 3] = [
            ParserSettings::default,
            || ParserSettings::default().indent(false),
            || ParserSettings::default().separate_json_attributes(true),
        ];
        for patched in [false, true] {
            for settings in settings {
                let mut data = if patched {
                    patched_security_chunk(vary_values)
                } else {
                    first_chunk("security_big_sample.evtx")
                };
                let chunk = data.parse(Arc::new(settings())).unwrap();
                let n = chunk.iter_raw().count();
                let each = |json| (0..n).map(|i| (i, json)).collect::<Vec<_>>();
                let both: Vec<_> = (0..n).flat_map(|i| [(i, false), (i, true)]).collect();
                for steps in [each(false), each(true), both] {
                    let before = prefix::REPLAYS.with(Cell::get);
                    let shared = render_steps(&chunk, &steps, true);
                    let after = prefix::REPLAYS.with(Cell::get);
                    assert_eq!(shared, render_steps(&chunk, &steps, false));
                    let rendered = shared.iter().filter(|(r, _)| *r == Ok(true)).count();
                    assert!(rendered > steps.len() / 2, "{rendered} of {}", steps.len());
                    let [replays, rewrites, moves]: [usize; 3] =
                        std::array::from_fn(|k| after[k] - before[k]);
                    assert!(
                        replays > 0 && rewrites > 0,
                        "{replays} replays, {rewrites} rewrites"
                    );
                    assert!(!patched || moves > 0, "no value changed length");
                }
            }
        }
    }

    /// A plan never outlives a record that this lane didn't render, nor covers a record whose
    /// payload is empty or not an element.
    #[test]
    fn a_plan_ends_with_its_record_shape() {
        let mut data = patched_security_chunk(|i, slots, bytes| {
            // Every third record's payload becomes binary data of the same length.
            if i % 3 == 2 && !slots.is_empty() {
                bytes[type_byte(slots, slots.len() - 1)] = value_ty::BINARY;
            }
        });
        let chunk = data.parse(Arc::new(ParserSettings::default())).unwrap();
        let mut cache = IrTemplateCache::with_capacity(0, &chunk.arena);
        let mut progs = JsonProgramCache::default();
        let mut renderer = CompiledRenderer::default();
        let (mut covered, mut missed) = (0, 0);
        for (i, raw) in chunk.iter_raw().enumerate() {
            let budget = Budget::new(0);
            let rendered = try_render_compiled(
                &raw.unwrap(),
                &chunk,
                Some(&mut cache),
                &mut progs,
                &mut renderer,
                &budget,
                &mut Vec::new(),
            );
            // JSON takes a payload only as an element: the lane misses the binary ones.
            let plan = progs.plan.get_mut().covers();
            if matches!(rendered, Ok(true)) {
                covered += usize::from(plan.is_some());
            } else {
                assert_eq!(plan, None, "record {i}");
                missed += 1;
            }
        }
        assert!(
            covered > 0 && missed > 0,
            "{covered} covered, {missed} missed"
        );
    }
}
