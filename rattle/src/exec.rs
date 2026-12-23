//! Writing records with the programs of their templates.

use crate::bytes::{Res, model, u16_at, u32_at, u64_at};
use crate::json;
use crate::keys::put_key;
use crate::names::Names;
use crate::out::{Out, Span};
use crate::program::{MAX_OUTPUT, Op, Part, Program};
use crate::text::{self, Mode};
use crate::tree::{Budget, Builder, DEFINITION, Tree, ends, template_body};
use crate::value::{Value, ty, width};
use crate::xml;

/// How deep instances may be embedded in one another in a record that programs write.
const MAX_NESTING: usize = 8;
const MAX_VALUES: usize = 4096;
/// The most bytes that a file's programs may take, and one chunk's.
const MAX_STORED: usize = 64 << 20;
const MAX_CHUNK_PROGRAMS: usize = 16 << 20;

/// Why a record isn't written by a program: something about it needs its tree.
struct Bail;

/// How a template is used, which its program depends on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Use {
    /// Where the definition is in the chunk.
    definition: u32,
    indent: u16,
    is_root: bool,
}

/// Stands for a template with no program.
const NO_PROGRAM: u32 = u32::MAX;
/// Stands for a value that is no element.
const NO_ELEMENT: u32 = u32::MAX;
/// Marks the number of a fragment. Any other is an instance's.
const FRAGMENT: u32 = 1 << 31;

#[derive(Clone, Copy)]
struct Slot {
    value: Value,
    /// Which instance or fragment the value is, or `NO_ELEMENT`.
    element: u32,
}

impl Slot {
    /// A value from its descriptor, a size and a type. Its bytes are at `off`.
    #[inline(always)]
    fn new(descriptor: u32, off: usize) -> Slot {
        Slot {
            value: Value {
                off: off as u32,
                len: descriptor & 0xffff,
                ty: (descriptor >> 16) as u8,
            },
            element: NO_ELEMENT,
        }
    }
}

/// A template instance in the record: its program, and its values in `slots`.
#[derive(Clone, Copy)]
struct Instance {
    program: u32,
    slots: Span,
}

/// A template that a program was made for, in some chunk.
struct Stored {
    hash: u64,
    used: Use,
    /// The definition's body, in the store's `bodies`.
    body: Span,
    /// The names it refers to that aren't in the body, in the store's `names`.
    names: Span,
    /// Whether any name that it refers to is in the body.
    names_inside: bool,
    program: u32,
}

/// The programs of a file's templates.
///
/// Most templates are in many chunks. One that is the same bytes, and refers to the same
/// names, is compiled once.
pub struct Programs {
    is_json: bool,
    programs: Vec<Program>,
    stored: Vec<Stored>,
    bodies: Vec<u8>,
    names: Vec<(u32, u32)>,
    stored_size: usize,
    /// What the programs that were compiled in this chunk may still take.
    chunk_size: usize,
    /// The current chunk's templates, and their programs.
    used: Vec<(Use, u32)>,
    /// The places in `used` of the last ones, by a hash.
    recent: [u32; RECENT],
}

const RECENT: usize = 64;

/// The first eight bytes at a time.
fn hash(bytes: &[u8]) -> u64 {
    let mut hash = bytes.len() as u64;
    let mut at = 0;
    while let Some(word) = u64_at(bytes, at) {
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        at += 8;
    }
    for &byte in &bytes[at..] {
        hash = (hash.rotate_left(5) ^ byte as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    hash
}

impl Programs {
    pub fn new(is_json: bool) -> Programs {
        Programs {
            is_json,
            programs: Vec::new(),
            stored: Vec::new(),
            bodies: Vec::new(),
            names: Vec::new(),
            stored_size: 0,
            chunk_size: MAX_CHUNK_PROGRAMS,
            used: Vec::new(),
            recent: [0; RECENT],
        }
    }

    pub fn start_chunk(&mut self) {
        self.used.clear();
        self.recent = [0; RECENT];
        self.chunk_size = MAX_CHUNK_PROGRAMS;
    }

    #[inline(always)]
    fn find(&mut self, used: Use) -> Option<u32> {
        let recent = (used.definition >> 2 ^ used.definition >> 9 ^ used.indent as u32) as usize;
        let recent = recent % RECENT;
        if let Some(entry) = self.used.get(self.recent[recent] as usize)
            && entry.0 == used
        {
            return Some(entry.1);
        }
        for at in 0..self.used.len() {
            if self.used[at].0 == used {
                self.recent[recent] = at as u32;
                return Some(self.used[at].1);
            }
        }
        None
    }
}

/// How the start of a program's last record was written.
///
/// The records of a template start with the same few values: the provider, the channel, the
/// computer. The next record's start is then a copy of the last one's, but for the values that
/// differ.
struct Start {
    /// The output that it is in, by its number, if it is known.
    output: Option<u64>,
    /// Where the last record's value descriptors are, and how many it has.
    descriptors: usize,
    count: usize,
    /// How many values the start is about: the ones before the first element or array.
    values: usize,
    /// Where the first value's bytes are.
    base: usize,
    /// Where the record starts in the output.
    out: usize,
    texts: Vec<StartText>,
    /// The length of the literals after the last text.
    rest: usize,
    /// The step after the start.
    step: usize,
}

/// The text of a value in the start of a record.
struct StartText {
    /// The length of the literals before it.
    before: usize,
    len: usize,
    /// The value, whose offset counts from the first one's.
    value: Value,
    mode: Mode,
}

impl Start {
    fn new() -> Start {
        Start {
            output: None,
            descriptors: 0,
            count: 0,
            values: 0,
            base: 0,
            out: 0,
            texts: Vec::new(),
            rest: 0,
            step: 0,
        }
    }
}

/// Where a long value's text is in the output.
///
/// Paths, accounts and SIDs come back from one record to the next, and copying their text costs
/// less than making it again.
#[derive(Clone, Copy)]
struct Recent {
    value: Value,
    mode: Mode,
    start: usize,
    end: usize,
}

impl Recent {
    /// No value that is looked for is this short.
    const NONE: Recent = Recent {
        value: Value {
            off: 0,
            len: 0,
            ty: ty::NULL,
        },
        mode: Mode::Raw,
        start: 0,
        end: 0,
    };

    /// How many are kept, each at its value's size modulo this. That is a power of two.
    const COUNT: usize = 64;
    /// The smallest value that is worth it.
    const SHORTEST: u32 = 20;
}

/// Everything that writing a chunk's records needs to keep from one to the next.
pub struct Renderer {
    pub names: Names,
    pub builder: Builder,
    pub programs: Programs,
    /// The record's values: the outermost instance's, and then those in each one in it.
    slots: Vec<Slot>,
    instances: Vec<Instance>,
    fragments: Vec<Span>,
    /// The elements of the fragments.
    tree: Tree,
    /// The start of each program's last record.
    starts: Vec<Start>,
    /// The program whose record `slots` is about.
    last: u32,
    /// Changes when what was written can't be copied any more.
    output: u64,
    recent: Vec<Recent>,
}

impl Renderer {
    pub fn new(is_json: bool) -> Renderer {
        Renderer {
            names: Names::new(),
            builder: Builder::new(),
            programs: Programs::new(is_json),
            slots: Vec::new(),
            instances: Vec::new(),
            fragments: Vec::new(),
            tree: Tree::new(),
            starts: Vec::new(),
            last: NO_PROGRAM,
            output: 0,
            recent: vec![Recent::NONE; Recent::COUNT],
        }
    }

    pub fn start_chunk(&mut self) {
        self.names.start_chunk();
        self.builder.start_chunk();
        self.programs.start_chunk();
        self.forget();
    }

    /// Forgets what is known of the output, because some of it is taken back.
    fn forget(&mut self) {
        self.output += 1;
        self.last = NO_PROGRAM;
        self.recent.fill(Recent::NONE);
    }

    /// Writes the record whose tokens are the `len` bytes at `start`, by the program of its
    /// template or by its tree.
    pub fn record(&mut self, data: &[u8], start: usize, len: usize, out: &mut Out) -> Res<usize> {
        let from = out.len();
        let mut budget = Budget::full();
        if self.compiled(data, start, len, out, &mut budget).is_ok() {
            if out.len() - from > MAX_OUTPUT {
                self.forget();
                return model("the record is too long");
            }
            return Ok(budget.spent());
        }
        self.forget();
        out.truncate(from);
        let mut budget = Budget::full();
        self.plain(data, start, len, out, &mut budget)?;
        Ok(budget.spent())
    }

    #[inline(never)]
    pub fn plain(
        &mut self,
        data: &[u8],
        start: usize,
        len: usize,
        out: &mut Out,
        budget: &mut Budget,
    ) -> Res<()> {
        let tree = &mut self.tree;
        let names = &mut self.names;
        self.builder.record(names, data, start, len, tree, budget)?;
        if self.programs.is_json {
            return json::write(tree, names, data, budget, out);
        }
        out.put(xml::DECLARATION);
        xml::write(tree, &[tree.root], 0, names, data, budget, out)
    }

    #[inline(always)]
    fn compiled(
        &mut self,
        data: &[u8],
        start: usize,
        len: usize,
        out: &mut Out,
        budget: &mut Budget,
    ) -> Result<(), Bail> {
        let bytes = &data[start..start + len];
        let at = instance_at(bytes).ok_or(Bail)?;
        self.instances.clear();
        if !self.fragments.is_empty() {
            self.fragments.clear();
        }
        let (instance, end) = self.scan(data, start + at, 0, 0, budget)?;
        if !ends(bytes, end - start) {
            return Err(Bail);
        }
        let mut exec = Exec {
            data,
            names: &self.names,
            programs: &self.programs.programs,
            slots: &self.slots,
            instances: &self.instances,
            fragments: &self.fragments,
            tree: &self.tree,
            budget,
            limit: out.len() + MAX_OUTPUT,
            start: &mut self.starts[instance.program as usize],
            output: self.output,
            recent: &mut self.recent,
            is_recording: false,
        };
        let step = exec.repeat_start(out);
        let done = if self.programs.is_json {
            exec.json(instance, step, out)
        } else {
            exec.xml(instance, step, out)
        };
        done.map_err(|_| Bail)
    }

    /// Checks every value of the template instance at `at`, after its token, and of those in
    /// it, so that writing them can't fail. Gives where the instance ends too.
    #[inline(always)]
    fn scan(
        &mut self,
        data: &[u8],
        at: usize,
        depth: usize,
        indent: u16,
        budget: &mut Budget,
    ) -> Result<(Instance, usize), Bail> {
        let definition = u32_at(data, at + 5).ok_or(Bail)?;
        let mut at = at + 9;
        if at == definition as usize {
            let (start, size) = template_body(data, definition).map_err(|_| Bail)?;
            at = start + size;
        }
        let count = u32_at(data, at).ok_or(Bail)? as usize;
        if count > MAX_VALUES {
            return Err(Bail);
        }
        let used = Use {
            definition,
            indent,
            is_root: depth == 0,
        };
        let program = match self.programs.find(used) {
            Some(program) => program,
            None => self.program(data, used, budget),
        };
        if program == NO_PROGRAM {
            return Err(Bail);
        }

        let mut descriptor = at + 4;
        let mut off = descriptor + count * 4;
        if off > data.len() {
            return Err(Bail);
        }
        let mut from = self.slots.len();
        let mut first = 0;
        if depth == 0 {
            from = 0;
            (first, off) = self.scan_start(data, program, descriptor, count);
            descriptor += first * 4;
            if off > data.len() {
                return Err(Bail);
            }
        }
        // Whether a value may be an element, which is looked at after the others.
        let mut has_elements = false;
        for i in first..count {
            let word = u32_at(data, descriptor).ok_or(Bail)?;
            descriptor += 4;
            let ty = (word >> 16) as u8;
            let len = (word & 0xffff) as usize;
            let end = off + len;
            if end > data.len() {
                return Err(Bail);
            }
            let fixed = width(ty);
            if fixed != 0 {
                if len != fixed {
                    return Err(Bail);
                }
            } else if ty == ty::UTF16 {
                if len % 2 != 0 {
                    return Err(Bail);
                }
            } else if ty != ty::NULL {
                let program = &self.programs.programs[program as usize];
                if !is_whole(ty, &data[off..end], i, program) {
                    return Err(Bail);
                }
                has_elements |= ty == ty::BINXML && len != 0;
            }
            self.slots.push(Slot::new(word, off));
            off = end;
        }
        let slots = Span::new(from, self.slots.len());
        let compiled = &self.programs.programs[program as usize];
        for &slot in &compiled.only_elements {
            if let Some(slot) = self.slots[from..].get(slot as usize)
                && slot.value.ty != ty::BINXML
                && !slot.value.is_empty(data)
            {
                return Err(Bail);
            }
        }
        if has_elements {
            for &slot in &compiled.no_elements {
                if let Some(slot) = self.slots[from..].get(slot as usize)
                    && is_element(&slot.value)
                {
                    return Err(Bail);
                }
            }
            self.scan_elements(data, program, slots, depth, budget)?;
        }
        Ok((Instance { program, slots }, off))
    }

    /// Makes the values of the record's start from the last one's, if they have the same types
    /// and sizes. Gives how many there are, and where the bytes of the next one are.
    #[inline(always)]
    fn scan_start(
        &mut self,
        data: &[u8],
        program: u32,
        descriptors: usize,
        count: usize,
    ) -> (usize, usize) {
        let off = descriptors + count * 4;
        if program as usize >= self.starts.len() {
            self.starts.resize_with(program as usize + 1, Start::new);
        }
        let start = &mut self.starts[program as usize];
        let len = start.values * 4;
        let is_last = self.last == program;
        self.last = program;
        if start.output != Some(self.output)
            || start.count != count
            || data[descriptors..descriptors + len]
                != data[start.descriptors..start.descriptors + len]
        {
            start.output = None;
            start.descriptors = descriptors;
            start.count = count;
            self.slots.clear();
            return (0, off);
        }
        if is_last {
            self.slots.truncate(start.values);
        } else {
            self.slots.clear();
            for i in 0..start.values {
                let word = u32_at(data, descriptors + i * 4).unwrap_or(0);
                self.slots.push(Slot::new(word, 0));
            }
        }
        start.descriptors = descriptors;
        let base = off;
        let mut off = off;
        for slot in &mut self.slots {
            // A SID holds its size too.
            if slot.value.ty == ty::SID && !is_whole_sid(data.get(off..), slot.value.len) {
                start.output = None;
                self.slots.clear();
                return (0, base);
            }
            slot.value.off = off as u32;
            off += slot.value.len as usize;
        }
        (start.values, off)
    }

    /// Scans the instances among the values in `slots`, and builds the fragments.
    #[inline(never)]
    fn scan_elements(
        &mut self,
        data: &[u8],
        program: u32,
        slots: Span,
        depth: usize,
        budget: &mut Budget,
    ) -> Result<(), Bail> {
        if depth == MAX_NESTING {
            return Err(Bail);
        }
        for i in 0..self.programs.programs[program as usize].elem_slots.len() {
            let program = &self.programs.programs[program as usize];
            let (slot, indent) = program.elem_slots[i];
            let Some(&Slot { value, .. }) = slots.of(&self.slots).get(slot as usize) else {
                continue;
            };
            if !is_element(&value) {
                continue;
            }
            let bytes = value.bytes(data);
            let start = value.off as usize;
            let element = if let Some(at) = instance_at(bytes) {
                let (instance, end) =
                    self.scan_inner(data, start + at, depth + 1, indent, budget)?;
                if !ends(bytes, end - start) {
                    return Err(Bail);
                }
                self.instances.push(instance);
                self.instances.len() as u32 - 1
            } else {
                // A program may leave the value out, and then its errors don't count.
                if self.programs.is_json || program.may_skip(slot) {
                    return Err(Bail);
                }
                if self.fragments.is_empty() {
                    self.tree.clear();
                }
                let roots =
                    self.builder
                        .fragment(&mut self.names, data, &value, &mut self.tree, budget);
                self.fragments.push(roots.map_err(|_| Bail)?);
                (self.fragments.len() as u32 - 1) | FRAGMENT
            };
            self.slots[slots.start as usize + slot as usize].element = element;
        }
        Ok(())
    }

    #[inline(never)]
    fn scan_inner(
        &mut self,
        data: &[u8],
        at: usize,
        depth: usize,
        indent: u16,
        budget: &mut Budget,
    ) -> Result<(Instance, usize), Bail> {
        self.scan(data, at, depth, indent, budget)
    }

    /// Finds or makes the program for a template that this chunk hasn't used in this way.
    #[inline(never)]
    fn program(&mut self, data: &[u8], used: Use, budget: &mut Budget) -> u32 {
        let program = self.find_or_compile(data, used, budget);
        self.programs.used.push((used, program));
        program
    }

    fn find_or_compile(&mut self, data: &[u8], used: Use, budget: &mut Budget) -> u32 {
        let Ok((start, len)) = template_body(data, used.definition) else {
            return NO_PROGRAM;
        };
        let body = &data[start..start + len];
        let hash = hash(body);
        for stored in &self.programs.stored {
            if stored.hash == hash
                && stored.used.indent == used.indent
                && stored.used.is_root == used.is_root
                && stored.body.of(&self.programs.bodies) == body
                && is_same_template(
                    stored,
                    &self.programs.names,
                    &mut self.names,
                    data,
                    used.definition,
                    len,
                )
            {
                return stored.program;
            }
        }
        if self.programs.chunk_size == 0 {
            return NO_PROGRAM;
        }

        let names = &mut self.names;
        let Ok(template) = self.builder.template(names, data, used.definition, budget) else {
            return NO_PROGRAM;
        };
        let tree = &template.tree;
        let mut compiled = None;
        if template.is_compilable() {
            compiled = if self.programs.is_json {
                json::compile_template(tree, used.is_root, names, data)
            } else {
                xml::compile_template(tree, used.indent, used.is_root, names, data)
            };
        }
        let mut size = len;
        let mut program = NO_PROGRAM;
        if let Some(compiled) = compiled {
            size += compiled.size();
            program = self.programs.programs.len() as u32;
            self.programs.programs.push(compiled);
        }
        self.programs.chunk_size = self.programs.chunk_size.saturating_sub(size);

        // What the names of a document in the definition are isn't kept.
        if !tree.spliced && self.programs.stored_size + size <= MAX_STORED {
            let store = &mut self.programs;
            store.stored_size += size;
            let from = store.names.len();
            let mut names_inside = false;
            for &(offset, name) in &template.names {
                let offset_ = offset as usize;
                names_inside |= offset_ >= start && offset_ < start + len;
                let end = match u16_at(data, offset_ + 6) {
                    Some(count) => offset_ + 10 + count as usize * 2,
                    None => usize::MAX,
                };
                if offset_ < start || end > start + len {
                    store.names.push((offset, name));
                }
            }
            let bodies = store.bodies.len();
            store.bodies.extend_from_slice(body);
            store.stored.push(Stored {
                hash,
                used,
                body: Span::new(bodies, store.bodies.len()),
                names: Span::new(from, store.names.len()),
                names_inside,
                program,
            });
        }
        program
    }
}

/// Whether the definition at `definition`, whose `len` bytes are the same as the stored one's,
/// refers to the same names.
fn is_same_template(
    stored: &Stored,
    stored_names: &[(u32, u32)],
    names: &mut Names,
    data: &[u8],
    definition: u32,
    len: usize,
) -> bool {
    let refs = stored.names.of(stored_names);
    if stored.used.definition != definition {
        // A name in the body follows the reference to it, which depends on where that is.
        let start = definition as usize + DEFINITION;
        let is_inside = |offset: u32| offset as usize >= start && (offset as usize) < start + len;
        if stored.names_inside || refs.iter().any(|name| is_inside(name.0)) {
            return false;
        }
    }
    for &(offset, name) in refs {
        if names.at(data, offset) != Ok(name) {
            return false;
        }
    }
    true
}

/// Where the values of a template instance start, if the tokens in `bytes` start with one.
#[inline(always)]
fn instance_at(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [0x0f, _, _, _, 0x0c, _, ..] => Some(5),
        [0x0c, ..] => Some(1),
        _ => None,
    }
}

/// Whether the SID that `bytes` start with has the size `len`.
#[inline(always)]
fn is_whole_sid(bytes: Option<&[u8]>, len: u32) -> bool {
    match bytes {
        Some([_, count, ..]) => len == 8 + 4 * *count as u32,
        _ => false,
    }
}

/// Whether a value whose size its type doesn't say is one that a program can write.
#[inline(never)]
fn is_whole(ty: u8, bytes: &[u8], slot: usize, program: &Program) -> bool {
    let len = bytes.len();
    match ty {
        ty::ANSI | ty::BINARY => true,
        ty::SIZE_T => len == 4 || len == 8,
        ty::SID => is_whole_sid(Some(bytes), len as u32),
        // The value's element has to be one that the program writes.
        ty::BINXML => {
            let is_element = matches!(
                bytes,
                [0x0c | 0x01 | 0x41, ..] | [0x0f, _, _, _, 0x0c | 0x01 | 0x41, ..]
            );
            let slot = slot as u16;
            len == 0 || is_element && program.elem_slots.iter().any(|entry| entry.0 == slot)
        }
        STRINGS => {
            len != 0
                && len % 2 == 0
                && bytes[len - 2] == 0
                && bytes[len - 1] == 0
                && program.expand_slots.contains(&(slot as u16))
        }
        _ => false,
    }
}

const STRINGS: u8 = ty::ARRAY | ty::UTF16;

/// The first string of an array of them, and the bytes after its NUL.
fn first_string(bytes: &[u8]) -> (&[u8], &[u8]) {
    let mut at = 0;
    while let Some(unit) = u16_at(bytes, at) {
        if unit == 0 {
            return (&bytes[..at], &bytes[at + 2..]);
        }
        at += 2;
    }
    (bytes, &[])
}

/// Runs programs on the values that `scan` checked.
struct Exec<'a> {
    data: &'a [u8],
    names: &'a Names,
    programs: &'a [Program],
    slots: &'a [Slot],
    instances: &'a [Instance],
    fragments: &'a [Span],
    tree: &'a Tree,
    budget: &'a mut Budget,
    limit: usize,
    start: &'a mut Start,
    output: u64,
    recent: &'a mut [Recent],
    /// Whether `start` is being made from what is written.
    is_recording: bool,
}

/// Whether the value is an embedded document. One with no bytes is as good as NULL.
fn is_element(value: &Value) -> bool {
    value.ty == ty::BINXML && value.len != 0
}

/// Whether a dependency on the value leaves an element out.
#[inline(always)]
fn is_null(slots: &[Slot], slot: u16) -> bool {
    match slots.get(slot as usize) {
        Some(slot) => {
            slot.value.ty == ty::NULL || slot.value.ty == ty::BINXML && slot.value.len == 0
        }
        None => false,
    }
}

fn are_null(slots: &[Slot], deps: &[u16]) -> bool {
    deps.iter().all(|&slot| is_null(slots, slot))
}

/// Whether the value's bytes, and not only its size, decide whether it is empty.
fn is_text(value: &Value) -> bool {
    value.len != 0 && value.is_string()
}

/// Whether two values of one size have the same bytes.
#[inline(always)]
fn is_same(data: &[u8], a: usize, b: usize, len: usize) -> bool {
    let mut at = 0;
    while at < len {
        let (Some(x), Some(y)) = (u64_at(data, a + at), u64_at(data, b + at)) else {
            return data[a + at..a + len] == data[b + at..b + len];
        };
        let left = len - at;
        if left <= 8 {
            // What follows the values doesn't count.
            return (x ^ y) << (64 - left * 8) == 0;
        }
        if x != y {
            return false;
        }
        at += 8;
    }
    true
}

impl Exec<'_> {
    /// Writes the record's start from the last one's if that is known, and else prepares to
    /// record it. Gives the step to go on with.
    #[inline(always)]
    fn repeat_start(&mut self, out: &mut Out) -> usize {
        let base = match self.slots.first() {
            Some(slot) => slot.value.off as usize,
            None => return 0,
        };
        let from = out.len();
        if self.start.output.is_none() || !self.repeat_texts(base, out) {
            out.truncate(from);
            self.record_start(base, from);
            return 0;
        }
        self.start.base = base;
        self.start.out = from;
        self.start.step
    }

    /// Writes the start of the record whose values are at `base`. This fails if a value that
    /// decides which steps run has become empty.
    #[inline(always)]
    fn repeat_texts(&mut self, base: usize, out: &mut Out) -> bool {
        let data = self.data;
        let start = &mut *self.start;
        // What is copied next starts at `from`, and what was looked at ends at `at`.
        let mut from = start.out;
        let mut at = from;
        for text in &mut start.texts {
            at += text.before;
            let value = text.value;
            let off = value.off as usize;
            let len = value.len as usize;
            if !is_same(data, base + off, start.base + off, len) {
                let value = Value {
                    off: (base + off) as u32,
                    ..value
                };
                if is_text(&value) && value.is_empty(data) {
                    return false;
                }
                out.repeat(from, at);
                from = at + text.len;
                let before = out.len();
                value.write(data, out, text.mode);
                at += text.len;
                text.len = out.len() - before;
            } else {
                at += text.len;
            }
        }
        out.repeat(from, at + start.rest);
        true
    }

    #[inline(never)]
    fn record_start(&mut self, base: usize, out: usize) {
        self.start.output = None;
        self.start.base = base;
        self.start.out = out;
        self.start.texts.clear();
        self.start.values = 0;
        for slot in self.slots {
            let value = slot.value;
            if value.ty == ty::BINXML
                || value.ty == STRINGS
                || is_text(&value) && value.is_empty(self.data)
            {
                break;
            }
            self.start.values += 1;
        }
        // Where the literals before the next text start, until the start is known.
        self.start.rest = out;
        self.is_recording = self.start.values != 0;
    }

    /// Ends the start before `step`, if that needs a value that isn't one of the start's.
    #[inline(never)]
    fn record_step(&mut self, step: usize, op: &Op, program: &Program, out: &Out) {
        let values = self.start.values;
        let is_known = |slot: u16| (slot as usize) < values;
        let goes_on = match op {
            Op::Lit(_) | Op::Comma => true,
            Op::Depends { slot, .. }
            | Op::Val { slot }
            | Op::AttrVal { slot, .. }
            | Op::Body { slot, .. }
            | Op::ChildSlot { slot, .. }
            | Op::LeafVal { slot, .. }
            | Op::SlotChild { slot, .. } => is_known(*slot),
            Op::LeftOut { deps, .. } => deps.of(&program.deps).iter().all(|slot| is_known(*slot)),
            Op::Elem { parts, content } => {
                let mut parts = parts.of(&program.parts).iter();
                content.is_none_or(is_known)
                    && parts.all(|part| match part {
                        Part::Literal(_) => true,
                        Part::Value { slot, .. } => is_known(*slot),
                    })
            }
        };
        if !goes_on {
            self.is_recording = false;
            self.start.rest = out.len() - self.start.rest;
            self.start.step = step;
            self.start.output = Some(self.output);
        }
    }

    #[inline(never)]
    fn record_text(&mut self, value: &Value, from: usize, to: usize, mode: Mode) {
        self.start.texts.push(StartText {
            before: from - self.start.rest,
            len: to - from,
            value: Value {
                off: value.off - self.start.base as u32,
                ..*value
            },
            mode,
        });
        self.start.rest = to;
    }

    /// Writes a value's text.
    #[inline(always)]
    fn text(&mut self, value: &Value, out: &mut Out, mode: Mode) {
        let from = out.len();
        if value.len >= Recent::SHORTEST {
            self.long_text(value, out, mode);
        } else {
            value.write(self.data, out, mode);
        }
        if self.is_recording {
            self.record_text(value, from, out.len(), mode);
        }
    }

    /// Writes a long value's text, from where it was written last if that is known.
    #[inline(never)]
    fn long_text(&mut self, value: &Value, out: &mut Out, mode: Mode) {
        let data = self.data;
        let recent = &mut self.recent[(value.len / 2) as usize % Recent::COUNT];
        if recent.value.len == value.len
            && recent.value.ty == value.ty
            && recent.mode == mode
            && recent.value.bytes(data) == value.bytes(data)
        {
            out.repeat(recent.start, recent.end);
            return;
        }
        let start = out.len();
        value.write(data, out, mode);
        *recent = Recent {
            value: *value,
            mode,
            start,
            end: out.len(),
        };
    }

    fn check_size(&self, out: &Out) -> Res<()> {
        if out.len() > self.limit {
            return model("the record is too long");
        }
        Ok(())
    }

    fn xml(&mut self, instance: Instance, step: usize, out: &mut Out) -> Res<()> {
        self.check_size(out)?;
        let data = self.data;
        let program = &self.programs[instance.program as usize];
        let lits = &program.lits[..];
        let slots = instance.slots.of(self.slots);
        let mut at = step;
        while let Some(op) = program.ops.get(at) {
            if self.is_recording {
                self.record_step(at, op, program, out);
            }
            at += 1;
            match op {
                Op::Lit(span) => out.put_span(lits, *span),
                Op::AttrVal { slot, pre } => {
                    if let Some(slot) = slots.get(*slot as usize)
                        && !slot.value.is_empty(data)
                    {
                        if slot.value.ty == ty::BINXML {
                            return model("an element in an attribute");
                        }
                        out.put_span(lits, *pre);
                        self.text(&slot.value, out, Mode::Attribute);
                        out.push(b'"');
                    }
                }
                Op::Body {
                    slot,
                    dependent,
                    prefix,
                    tail_text,
                    tail_elem,
                    indent,
                } => {
                    let value = match slots.get(*slot as usize) {
                        None => {
                            out.put_span(lits, *prefix);
                            out.put_span(lits, *tail_text);
                            continue;
                        }
                        Some(slot) if slot.element != NO_ELEMENT => {
                            out.put_span(lits, *prefix);
                            out.push(b'\n');
                            self.xml_element(slot.element, *indent + xml::INDENT, out)?;
                            out.put_span(lits, *tail_elem);
                            continue;
                        }
                        Some(slot) => &slot.value,
                    };
                    if value.ty == STRINGS {
                        let mut rest = value.bytes(data);
                        while !rest.is_empty() {
                            self.check_size(out)?;
                            let (item, after) = first_string(rest);
                            rest = after;
                            out.put_span(lits, *prefix);
                            text::utf16(out, item, 0, item.len(), Mode::Text);
                            out.put_span(lits, *tail_text);
                        }
                        continue;
                    }
                    if *dependent && is_null(slots, *slot) {
                        continue;
                    }
                    out.put_span(lits, *prefix);
                    self.text(value, out, Mode::Text);
                    out.put_span(lits, *tail_text);
                }
                Op::Depends { slot, len, open } => {
                    if is_null(slots, *slot) {
                        at += *len as usize;
                    } else {
                        out.put_span(lits, *open);
                    }
                }
                Op::LeftOut {
                    deps,
                    len,
                    empty,
                    open,
                } => {
                    if are_null(slots, deps.of(&program.deps)) {
                        out.put_span(lits, *empty);
                        at += *len as usize;
                    } else {
                        out.put_span(lits, *open);
                    }
                }
                Op::Val { slot } => {
                    if let Some(slot) = slots.get(*slot as usize) {
                        if is_element(&slot.value) {
                            return model("an element in an attribute");
                        }
                        self.text(&slot.value, out, Mode::Attribute);
                    }
                }
                Op::ChildSlot {
                    slot,
                    optional,
                    indent,
                    ind,
                } => {
                    let Some(slot) = slots.get(*slot as usize) else {
                        continue;
                    };
                    if slot.element != NO_ELEMENT {
                        self.xml_element(slot.element, *indent, out)?;
                    } else if !*optional || !slot.value.is_empty(data) {
                        out.put_span(lits, *ind);
                        self.text(&slot.value, out, Mode::Text);
                        out.push(b'\n');
                    }
                }
                Op::Comma | Op::LeafVal { .. } | Op::Elem { .. } | Op::SlotChild { .. } => {
                    return model("a step for JSON");
                }
            }
        }
        Ok(())
    }

    #[inline(never)]
    fn xml_element(&mut self, element: u32, indent: u16, out: &mut Out) -> Res<()> {
        if element & FRAGMENT == 0 {
            return self.xml(self.instances[element as usize], 0, out);
        }
        let roots = self.fragments[(element & !FRAGMENT) as usize].of(&self.tree.roots);
        xml::write(
            self.tree,
            roots,
            indent,
            self.names,
            self.data,
            self.budget,
            out,
        )
    }

    #[inline(always)]
    fn json_value(&mut self, value: &Value, out: &mut Out) {
        if value.is_bare() {
            self.text(value, out, Mode::Json);
        } else {
            out.push(b'"');
            self.text(value, out, Mode::Json);
            out.push(b'"');
        }
    }

    fn json(&mut self, instance: Instance, step: usize, out: &mut Out) -> Res<()> {
        self.check_size(out)?;
        let data = self.data;
        let program = &self.programs[instance.program as usize];
        let lits = &program.lits[..];
        let slots = instance.slots.of(self.slots);
        let mut at = step;
        while let Some(op) = program.ops.get(at) {
            if self.is_recording {
                self.record_step(at, op, program, out);
            }
            at += 1;
            match op {
                Op::Lit(span) => out.put_span(lits, *span),
                Op::LeafVal {
                    slot,
                    dependent,
                    prefix,
                    empty,
                } => {
                    if *dependent && is_null(slots, *slot) {
                        continue;
                    }
                    out.put_span(lits, *prefix);
                    let Some(slot) = slots.get(*slot as usize) else {
                        out.put_span(lits, *empty);
                        continue;
                    };
                    if slot.value.ty == STRINGS {
                        self.json_strings(slot.value.bytes(data), out);
                    } else if slot.value.is_empty(data) {
                        out.put_span(lits, *empty);
                    } else if slot.element != NO_ELEMENT {
                        let Some(&inner) = self.instances.get(slot.element as usize) else {
                            return model("an element that wasn't scanned");
                        };
                        let name = self.programs[inner.program as usize].root_name;
                        out.push(b'{');
                        put_key(out, self.names.text(name), 0);
                        self.json(inner, 0, out)?;
                        out.push(b'}');
                    } else {
                        self.json_value(&slot.value, out);
                    }
                }
                Op::Depends { slot, len, open } => {
                    if is_null(slots, *slot) {
                        at += *len as usize;
                    } else {
                        out.put_span(lits, *open);
                    }
                }
                Op::LeftOut {
                    deps,
                    len,
                    empty,
                    open,
                } => {
                    if are_null(slots, deps.of(&program.deps)) {
                        out.put_span(lits, *empty);
                        at += *len as usize;
                    } else {
                        out.put_span(lits, *open);
                    }
                }
                Op::Comma => {
                    if out.last() != Some(b'{') {
                        out.push(b',');
                    }
                }
                Op::Elem { parts, content } => {
                    let content = match content {
                        Some(slot) => slots.get(*slot as usize),
                        None => None,
                    };
                    self.json_attrs(parts.of(&program.parts), content, lits, slots, out);
                }
                Op::SlotChild {
                    slot,
                    names,
                    lead_comma,
                } => {
                    let Some(slot) = slots.get(*slot as usize) else {
                        continue;
                    };
                    let Some(&inner) = self.instances.get(slot.element as usize) else {
                        continue;
                    };
                    let name = self.programs[inner.program as usize].root_name;
                    let mut number = 0;
                    for entry in names.of(&program.names) {
                        if entry.0 == name {
                            number = entry.1;
                        }
                    }
                    if *lead_comma {
                        out.push(b',');
                    }
                    put_key(out, self.names.text(name), number);
                    self.json(inner, 0, out)?;
                }
                Op::Val { .. } | Op::AttrVal { .. } | Op::Body { .. } | Op::ChildSlot { .. } => {
                    return model("a step for XML");
                }
            }
        }
        Ok(())
    }

    /// Writes an array of strings as one, or as an array if there are more.
    fn json_strings(&self, bytes: &[u8], out: &mut Out) {
        let (mut item, mut rest) = first_string(bytes);
        let is_array = !rest.is_empty();
        if is_array {
            out.push(b'[');
        }
        loop {
            out.push(b'"');
            text::utf16(out, item, 0, item.len(), Mode::Json);
            out.push(b'"');
            if rest.is_empty() {
                break;
            }
            out.push(b',');
            (item, rest) = first_string(rest);
        }
        if is_array {
            out.push(b']');
        }
    }

    /// Writes an element with attributes, the ones that aren't empty.
    fn json_attrs(
        &mut self,
        parts: &[Part],
        content: Option<&Slot>,
        lits: &[u8],
        slots: &[Slot],
        out: &mut Out,
    ) {
        let mut wrote = false;
        for part in parts {
            let (member, value) = match part {
                Part::Literal(member) => (*member, None),
                Part::Value { key, slot } => match slots.get(*slot as usize) {
                    Some(slot) if !slot.value.is_empty(self.data) => (*key, Some(&slot.value)),
                    _ => continue,
                },
            };
            if wrote {
                out.push(b',');
            } else {
                out.put(b"{\"#attributes\":{");
            }
            wrote = true;
            out.put_span(lits, member);
            if let Some(value) = value {
                self.json_value(value, out);
            }
        }
        let content = match content {
            Some(slot) if !slot.value.is_empty(self.data) => Some(&slot.value),
            _ => None,
        };
        if !wrote {
            match content {
                Some(value) => self.json_value(value, out),
                None => out.put(b"null"),
            }
            return;
        }
        out.push(b'}');
        if let Some(value) = content {
            out.put(b",\"#text\":");
            self.json_value(value, out);
        }
        out.push(b'}');
    }
}
