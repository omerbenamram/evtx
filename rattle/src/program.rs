//! Templates compiled to programs, and what the two compilers share.
//!
//! A program writes what the walk over a template's tree would write, for any values that
//! `scan` lets through. Records come from few templates, so most of them are a few copies of
//! literal bytes with values in between.

use crate::bytes::{Res, model};
use crate::keys::Keys;
use crate::names::{NameId, Names};
use crate::out::{Out, Span};
use crate::tree::{Budget, Element, MAX_NODES, Node, Tree};

/// The most bytes that one record may be written as.
pub const MAX_OUTPUT: usize = 16 << 20;
/// The most literal bytes of one program.
const MAX_PROGRAM: usize = 1 << 20;

/// One step of a program. A `Span` is a range of its literals unless it says otherwise.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    Lit(Span),
    /// Skips the next `len` steps if the value is NULL, and else writes `open`.
    Depends {
        slot: u16,
        len: u32,
        open: Span,
    },
    /// Writes `empty` and skips the next `len` steps if all of the values in `deps`, a range
    /// of the program's `deps`, are NULL, and else writes `open`.
    LeftOut {
        deps: Span,
        len: u32,
        empty: Span,
        open: Span,
    },

    /// XML: a value in an attribute that has other text too.
    Val {
        slot: u16,
    },
    /// XML: an attribute that is one value, which is left out if it is empty.
    AttrVal {
        slot: u16,
        pre: Span,
    },
    /// XML: an element that holds one value.
    Body {
        slot: u16,
        /// Whether a NULL leaves the element out.
        dependent: bool,
        /// What is before the value, after it, and after it if it is an element.
        prefix: Span,
        tail_text: Span,
        tail_elem: Span,
        indent: u16,
    },
    /// XML: a value on lines of its own.
    ChildSlot {
        slot: u16,
        optional: bool,
        indent: u16,
        ind: Span,
    },

    /// JSON: a comma, unless the object has no member yet.
    Comma,
    /// JSON: a member that is one value.
    LeafVal {
        slot: u16,
        dependent: bool,
        prefix: Span,
        empty: Span,
    },
    /// JSON: an element with attributes. `parts` is a range of the program's `parts`.
    Elem {
        parts: Span,
        content: Option<u16>,
    },
    /// JSON: a member that is an embedded element, after ones with the names in `names`, a
    /// range of the program's `names`.
    SlotChild {
        slot: u16,
        names: Span,
        lead_comma: bool,
    },
}

/// A JSON attribute: a whole member, or the key for a value.
#[derive(Clone, Copy, Debug)]
pub enum Part {
    Literal(Span),
    Value { key: Span, slot: u16 },
}

#[derive(Default)]
pub struct Program {
    pub lits: Vec<u8>,
    pub ops: Vec<Op>,
    pub deps: Vec<u16>,
    pub parts: Vec<Part>,
    /// The names of members, and how many have each.
    pub names: Vec<(NameId, u32)>,
    /// The values that may be elements, and how deep each is indented.
    pub elem_slots: Vec<(u16, u16)>,
    pub expand_slots: Vec<u16>,
    /// The values that `Depends` and `LeftOut` may skip.
    guarded_slots: Vec<u16>,
    /// JSON: the values that must not be elements, and those that must be ones or empty.
    pub no_elements: Vec<u16>,
    pub only_elements: Vec<u16>,
    pub root_name: NameId,
}

impl Program {
    pub fn size(&self) -> usize {
        self.lits.len()
            + self.ops.len() * size_of::<Op>()
            + self.deps.len() * 2
            + self.parts.len() * size_of::<Part>()
            + self.names.len() * 8
            + self.elem_slots.len() * 4
            + self.expand_slots.len() * 2
            + self.guarded_slots.len() * 2
            + self.no_elements.len() * 2
            + self.only_elements.len() * 2
            + size_of::<Program>()
    }

    pub fn may_skip(&self, slot: u16) -> bool {
        self.guarded_slots.contains(&slot)
    }

    /// The values that the steps from `from` to `to` write.
    fn slots(&self, from: usize, to: usize) -> Vec<u16> {
        let mut slots = Vec::new();
        for op in &self.ops[from..to] {
            match *op {
                Op::Lit(_) | Op::Depends { .. } | Op::LeftOut { .. } | Op::Comma => {}
                Op::Val { slot }
                | Op::AttrVal { slot, .. }
                | Op::Body { slot, .. }
                | Op::ChildSlot { slot, .. }
                | Op::LeafVal { slot, .. }
                | Op::SlotChild { slot, .. } => slots.push(slot),
                Op::Elem { parts, content } => {
                    for part in parts.of(&self.parts) {
                        if let Part::Value { slot, .. } = part {
                            slots.push(*slot);
                        }
                    }
                    if let Some(slot) = content {
                        slots.push(slot);
                    }
                }
            }
        }
        slots
    }

    /// Whether no value is written twice, which `scan` and `exec` count on.
    fn uses_each_slot_once(&self) -> bool {
        let mut slots = self.slots(0, self.ops.len());
        slots.sort_unstable();
        for i in 1..slots.len() {
            if slots[i - 1] == slots[i] {
                return false;
            }
        }
        true
    }

    fn find_guarded_slots(&mut self) {
        let mut guarded = Vec::new();
        for at in 0..self.ops.len() {
            if let Op::Depends { len, .. } | Op::LeftOut { len, .. } = self.ops[at] {
                guarded.extend_from_slice(&self.slots(at + 1, at + 1 + len as usize));
            }
        }
        self.guarded_slots = guarded;
    }
}

/// A walk over a tree that writes its text, or that writes literals and steps for a template.
pub struct Walk<'a> {
    pub tree: &'a Tree,
    pub names: &'a Names,
    pub data: &'a [u8],
    pub out: &'a mut Out,
    pub budget: &'a mut Budget,
    /// The most bytes that `out` may have.
    limit: usize,
    /// Whether the tree is a template's.
    pub compiling: bool,
    pub program: Program,
    /// The keys of the JSON objects that are open.
    pub keys: Keys,
    /// Where the literals start that no step writes yet.
    run: usize,
}

/// Where a `Depends` or a `LeftOut` goes, once what it guards is written.
pub struct Guard(usize);

impl<'a> Walk<'a> {
    /// A walk that writes a record after what `out` has.
    pub fn new(
        tree: &'a Tree,
        names: &'a Names,
        data: &'a [u8],
        out: &'a mut Out,
        budget: &'a mut Budget,
    ) -> Walk<'a> {
        Walk {
            limit: out.len() + MAX_OUTPUT,
            tree,
            names,
            data,
            out,
            budget,
            compiling: false,
            program: Program::default(),
            keys: Keys::default(),
            run: 0,
        }
    }

    pub fn check_size(&self) -> Res<()> {
        if self.out.len() > self.limit {
            return model("the record is too long");
        }
        Ok(())
    }

    /// Called for each element. Only one that can be there twice counts here: what the others
    /// take was counted when they were built.
    pub fn visit(&mut self, element: &Element) -> Res<()> {
        if self.tree.shared {
            let nodes = 1 + self.tree.attrs(element).len() + self.tree.kids(element).len();
            self.budget.spend(nodes)?;
        }
        self.check_size()
    }

    /// Counts nodes that are looked at more than once, which can't fail.
    pub fn charge(&mut self, nodes: usize) {
        if self.tree.shared {
            self.budget.nodes = self.budget.nodes.saturating_sub(nodes);
        }
    }

    /// Ends the current run of literals, for a step that isn't `Lit` to hold.
    pub fn take_run(&mut self) -> Span {
        let span = Span::new(self.run, self.out.len());
        self.run = self.out.len();
        span
    }

    /// Adds a step for the literals so far.
    pub fn flush(&mut self) {
        let span = self.take_run();
        if !span.is_empty() {
            self.program.ops.push(Op::Lit(span));
        }
    }

    pub fn push(&mut self, op: Op) {
        self.program.ops.push(op);
    }

    pub fn open_guard(&mut self) -> Guard {
        self.flush();
        // Skips nothing until the guard is closed.
        self.push(Op::Depends {
            slot: 0,
            len: 0,
            open: Span::EMPTY,
        });
        Guard(self.program.ops.len() - 1)
    }

    /// Gives how many steps `guard` skips, and the literals to write if it doesn't.
    fn close_guard(&mut self, guard: &Guard) -> (u32, Span) {
        self.flush();
        let ops = &mut self.program.ops;
        let mut open = Span::EMPTY;
        if let Some(Op::Lit(first)) = ops.get(guard.0 + 1) {
            open = *first;
            ops.remove(guard.0 + 1);
        }
        ((ops.len() - guard.0 - 1) as u32, open)
    }

    /// Makes what was written since `guard` depend on a value.
    pub fn close_depends(&mut self, guard: Guard, slot: u16) {
        self.flush();
        let ops = &mut self.program.ops;
        if ops.len() == guard.0 + 2 {
            // One step that writes the same value can look at it itself.
            let alone = match &mut ops[guard.0 + 1] {
                Op::Body {
                    slot: body,
                    dependent,
                    ..
                } if *body == slot => Some(dependent),
                Op::LeafVal {
                    slot: leaf,
                    dependent,
                    ..
                } if *leaf == slot => Some(dependent),
                _ => None,
            };
            if let Some(dependent) = alone {
                *dependent = true;
                ops.remove(guard.0);
                return;
            }
        }
        let (len, open) = self.close_guard(&guard);
        self.program.ops[guard.0] = Op::Depends { slot, len, open };
    }

    /// Makes what was written since `guard` be `empty` if every child of `element` is left out.
    pub fn close_left_out(&mut self, guard: Guard, element: &Element, empty: Span) {
        let from = self.program.deps.len();
        for kid in self.tree.kids(element) {
            if let Node::Element(id) = kid
                && let Some(slot) = self.tree.element(*id).dependency()
            {
                self.program.deps.push(slot);
            }
        }
        let deps = Span::new(from, self.program.deps.len());
        let (len, open) = self.close_guard(&guard);
        self.program.ops[guard.0] = Op::LeftOut {
            deps,
            len,
            empty,
            open,
        };
    }
}

/// Bails out of compiling: records of the template are then written from their trees.
pub fn bail<T>() -> Res<T> {
    model("the template has no program")
}

/// Compiles a template's tree with `write`, or gives `None` if it has no program.
pub fn compile(
    tree: &Tree,
    names: &Names,
    data: &[u8],
    write: impl FnOnce(&mut Walk) -> Res<()>,
) -> Option<Program> {
    let mut lits = Out::with_capacity(512);
    let mut budget = Budget { nodes: MAX_NODES };
    let mut walk = Walk::new(tree, names, data, &mut lits, &mut budget);
    walk.limit = MAX_PROGRAM;
    walk.compiling = true;
    write(&mut walk).ok()?;
    walk.check_size().ok()?;
    walk.flush();
    let mut program = walk.program;
    if !program.uses_each_slot_once() {
        return None;
    }
    program.find_guarded_slots();
    program.root_name = tree.element(tree.root).name;
    program.lits = lits.into_vec();
    Some(program)
}

/// Whether every child of `element` depends on a value. One of a mix has no program.
pub fn children_all_depend(tree: &Tree, element: &Element) -> Res<bool> {
    let mut elements = 0;
    let mut dependent = 0;
    let kids = tree.kids(element);
    for kid in kids {
        if let Node::Element(id) = kid {
            elements += 1;
            if tree.element(*id).dependency().is_some() {
                dependent += 1;
            }
        }
    }
    let all = elements > 0 && dependent == elements;
    if all && elements < kids.len() {
        return bail();
    }
    Ok(all)
}

pub fn is_hole(node: &Node) -> bool {
    matches!(node, Node::Hole { .. })
}

pub fn has_hole_in_attrs(tree: &Tree, element: &Element) -> bool {
    let mut attrs = tree.attrs(element).iter();
    attrs.any(|attr| tree.value(attr).iter().any(is_hole))
}

/// Whether what the element's children are written as depends on the values, and how.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Children {
    Empty,
    /// One value.
    Hole {
        slot: u16,
    },
    /// Text on the element's own line.
    Inline,
    /// Elements, on lines of their own.
    Lines,
    Bail,
}

/// Whether the node is text, and isn't empty.
pub fn is_text(node: &Node, data: &[u8]) -> bool {
    match node {
        Node::Value(value) | Node::CData(value) => !value.is_empty(data),
        Node::Entity(_) | Node::CharRef(_) => true,
        Node::Element(_) | Node::Hole { .. } | Node::PiTarget(_) | Node::PiData(_) => false,
    }
}

pub fn classify(tree: &Tree, element: &Element, data: &[u8]) -> Children {
    let kids = tree.kids(element);
    match kids {
        [] => return Children::Empty,
        [Node::Hole { id, .. }] => return Children::Hole { slot: *id },
        _ => {}
    }
    let has_element = element.has_element;
    if !kids.iter().any(is_hole) {
        return if has_element {
            Children::Lines
        } else {
            Children::Inline
        };
    }
    if has_element && !kids.iter().any(|kid| is_text(kid, data)) {
        return Children::Lines;
    }
    Children::Bail
}

/// The character that an entity of XML's own stands for.
pub fn predefined_entity(name: &[u8]) -> Option<u8> {
    match name {
        b"quot" => Some(b'"'),
        b"apos" => Some(b'\''),
        b"amp" => Some(b'&'),
        b"lt" => Some(b'<'),
        b"gt" => Some(b'>'),
        _ => None,
    }
}
