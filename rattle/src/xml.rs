//! Writing a tree as XML, and compiling a template to a program that does.

use crate::bytes::{Res, model};
use crate::names::Names;
use crate::out::Out;
use crate::program::{
    Children, Guard, Op, Program, Walk, bail, children_all_depend, classify, compile,
    has_hole_in_attrs, is_text, predefined_entity,
};
use crate::text::{self, Mode};
use crate::tree::{Attr, Budget, Element, MAX_DEPTH, Node, Tree};
use crate::value::Value;

pub const DECLARATION: &[u8] = b"<?xml version=\"1.0\" encoding=\"utf-8\"?>\n";
pub const INDENT: u16 = 2;

/// Writes the elements `roots` of `tree`, `indent` spaces in.
pub fn write(
    tree: &Tree,
    roots: &[u32],
    indent: u16,
    names: &Names,
    data: &[u8],
    budget: &mut Budget,
    out: &mut Out,
) -> Res<()> {
    let mut walk = Walk::new(tree, names, data, out, budget);
    for &root in roots {
        walk.xml_element(root, indent)?;
    }
    walk.check_size()
}

/// Compiles the template `tree`, whose element is written `indent` spaces in.
pub fn compile_template(
    tree: &Tree,
    indent: u16,
    is_root: bool,
    names: &Names,
    data: &[u8],
) -> Option<Program> {
    compile(tree, names, data, |walk| {
        if is_root {
            walk.out.put(DECLARATION);
        }
        walk.xml_element(tree.root, indent)
    })
}

/// An element whose children are on lines of their own.
struct Open {
    /// Where the start tag ends.
    end: usize,
    /// Where the element starts, if it is written empty when all its children are left out.
    left_out: Option<(Guard, usize)>,
}

impl Walk<'_> {
    fn xml_element(&mut self, id: u32, indent: u16) -> Res<()> {
        let tree = self.tree;
        let element = tree.element(id);
        let Some(open) = self.xml_start(element, indent)? else {
            return Ok(());
        };
        let inner = indent + INDENT;
        for kid in tree.kids(element) {
            match *kid {
                Node::Element(child) => self.xml_child(child, inner)?,
                Node::Hole { id, optional } => self.xml_child_slot(id, optional, inner)?,
                node => {
                    self.check_size()?;
                    self.out.spaces(inner as usize);
                    self.xml_literal(&node, false)?;
                    self.out.push(b'\n');
                }
            }
        }
        self.out.spaces(indent as usize);
        self.xml_end_tag(element);
        self.check_size()?;
        if let Some((guard, start)) = open.left_out {
            self.flush();
            self.out.repeat(start, open.end);
            self.xml_end_tag(element);
            let empty = self.take_run();
            self.close_left_out(guard, element, empty);
        }
        Ok(())
    }

    fn xml_child(&mut self, id: u32, indent: u16) -> Res<()> {
        let dependency = self.tree.element(id).dependency();
        match dependency {
            Some(slot) if self.compiling => {
                let guard = self.open_guard();
                self.xml_element(id, indent)?;
                self.close_depends(guard, slot);
                Ok(())
            }
            _ => self.xml_element(id, indent),
        }
    }

    fn xml_child_slot(&mut self, slot: u16, optional: bool, indent: u16) -> Res<()> {
        if !self.compiling {
            return model("a substitution outside a template");
        }
        self.check_size()?;
        self.flush();
        self.out.spaces(indent as usize);
        let ind = self.take_run();
        self.program.elem_slots.push((slot, indent));
        self.push(Op::ChildSlot {
            slot,
            optional,
            indent,
            ind,
        });
        Ok(())
    }

    fn xml_end_tag(&mut self, element: &Element) {
        self.out.put(b"</");
        self.out.put(self.names.text(element.name));
        self.out.put(b">\n");
    }

    /// Writes the start tag, and all of the element unless its children need lines.
    fn xml_start(&mut self, element: &Element, indent: u16) -> Res<Option<Open>> {
        self.visit(element)?;
        let children = classify(self.tree, element, self.data);
        let mut expand = false;
        let mut left_out = None;
        if self.compiling {
            expand = element.attrs.is_empty()
                && element.name == crate::names::DATA
                && matches!(children, Children::Hole { .. });
            if !expand && children_all_depend(self.tree, element)? {
                if has_hole_in_attrs(self.tree, element) {
                    return bail();
                }
                left_out = Some((self.open_guard(), self.out.len()));
            }
            if expand {
                self.flush();
            }
        }

        self.out.spaces(indent as usize);
        self.out.push(b'<');
        self.out.put(self.names.text(element.name));
        let tree = self.tree;
        for attr in tree.attrs(element) {
            self.check_size()?;
            self.xml_attr(attr)?;
        }

        match children {
            Children::Hole { slot } => {
                if !self.compiling {
                    return model("a substitution outside a template");
                }
                self.out.push(b'>');
                let prefix = self.take_run();
                self.xml_end_tag(element);
                let tail_text = self.take_run();
                self.out.spaces(indent as usize);
                self.xml_end_tag(element);
                let tail_elem = self.take_run();
                self.program.elem_slots.push((slot, indent + INDENT));
                if expand {
                    self.program.expand_slots.push(slot);
                }
                self.push(Op::Body {
                    slot,
                    dependent: false,
                    prefix,
                    tail_text,
                    tail_elem,
                    indent,
                });
            }
            Children::Empty if element.self_closing => self.out.put(b"/>\n"),
            Children::Empty => {
                self.out.push(b'>');
                self.xml_end_tag(element);
            }
            Children::Inline => {
                self.out.push(b'>');
                self.xml_inline(tree.kids(element))?;
                self.xml_end_tag(element);
            }
            Children::Lines => {
                if !self.compiling && (indent / INDENT) as usize >= MAX_DEPTH {
                    return model("elements nested too deeply");
                }
                self.out.push(b'>');
                let end = self.out.len();
                self.out.push(b'\n');
                // The end tag of the element without its children has a line break of its own.
                return Ok(Some(Open { end, left_out }));
            }
            Children::Bail => return bail(),
        }
        Ok(None)
    }

    fn xml_inline(&mut self, nodes: &[Node]) -> Res<()> {
        let mut at = 0;
        while let Some(node) = nodes.get(at) {
            self.check_size()?;
            at += 1;
            match node {
                Node::PiTarget(name) => {
                    let name = self.names.text(*name);
                    if name.eq_ignore_ascii_case(b"xml") {
                        return model("a processing instruction named `xml`");
                    }
                    self.out.put(b"<?");
                    self.out.put(name);
                    if let Some(Node::PiData(data)) = nodes.get(at) {
                        at += 1;
                        self.out.push(b' ');
                        let text = self.xml_raw(data);
                        self.put_split(&text, b"?>", 1, b" ");
                    }
                    self.out.put(b"?>");
                }
                Node::PiData(_) => return model("the text of no processing instruction"),
                node => self.xml_literal(node, false)?,
            }
        }
        Ok(())
    }

    /// The text of a CDATA section or a processing instruction, which can't be escaped.
    fn xml_raw(&mut self, value: &Value) -> Vec<u8> {
        let start = self.out.len();
        value.write(self.data, self.out, Mode::Raw);
        text::allow_in_xml(self.out, start);
        self.out.split_off(start)
    }

    /// Writes `text` with `between` after the first `keep` bytes of each `end` in it.
    fn put_split(&mut self, text: &[u8], end: &[u8], keep: usize, between: &[u8]) {
        let mut from = 0;
        for at in 0..text.len() {
            if text[at..].starts_with(end) {
                self.out.put(&text[from..at + keep]);
                self.out.put(between);
                from = at + keep;
            }
        }
        self.out.put(&text[from..]);
    }

    fn xml_literal(&mut self, node: &Node, in_attr: bool) -> Res<()> {
        let mode = if in_attr { Mode::Attribute } else { Mode::Text };
        match node {
            Node::Value(value) => value.write(self.data, self.out, mode),
            Node::CData(value) if in_attr => value.write(self.data, self.out, mode),
            Node::CData(value) => {
                let text = self.xml_raw(value);
                self.out.put(b"<![CDATA[");
                self.put_split(&text, b"]]>", 2, b"]]><![CDATA[");
                self.out.put(b"]]>");
            }
            Node::Entity(name) => {
                let name = self.names.text(*name);
                let known = predefined_entity(name).is_some();
                self.out.put(if known { b"&" } else { b"&amp;" });
                self.out.put(name);
                self.out.push(b';');
            }
            Node::CharRef(code) => match *code {
                0x09 | 0x0a | 0x0d | 0x20..=0xd7ff | 0xe000..=0xfffd => {
                    self.out.put(b"&#");
                    text::decimal(self.out, *code as u64);
                    self.out.push(b';');
                }
                _ => self.out.push(b'_'),
            },
            Node::PiTarget(_) | Node::PiData(_) => {}
            Node::Element(_) => return model("an element in text"),
            Node::Hole { .. } => return model("a substitution outside a template"),
        }
        Ok(())
    }

    fn xml_attr(&mut self, attr: &Attr) -> Res<()> {
        let value = self.tree.value(attr);
        self.charge(value.len());
        let mut holes = 0;
        let mut only = 0;
        let mut has_text = false;
        for node in value {
            match node {
                Node::Hole { id, .. } => {
                    holes += 1;
                    only = *id;
                }
                Node::Element(_) => return model("an element in an attribute"),
                Node::PiTarget(_) | Node::PiData(_) => {
                    return model("a processing instruction in an attribute");
                }
                Node::CData(_) => has_text = true,
                node => has_text |= is_text(node, self.data),
            }
        }
        if holes > 0 && !self.compiling {
            return model("a substitution outside a template");
        }
        if holes == 0 && !has_text {
            return Ok(());
        }
        if holes > 0 && !has_text {
            // An attribute of one value is left out if that is empty. One of several would
            // be if all of them were.
            if holes > 1 {
                return bail();
            }
            self.flush();
            self.xml_attr_start(attr);
            let pre = self.take_run();
            self.push(Op::AttrVal { slot: only, pre });
            return Ok(());
        }
        self.xml_attr_start(attr);
        for node in value {
            self.check_size()?;
            if let Node::Hole { id, .. } = node {
                self.flush();
                self.push(Op::Val { slot: *id });
            } else {
                self.xml_literal(node, true)?;
            }
        }
        self.out.push(b'"');
        Ok(())
    }

    fn xml_attr_start(&mut self, attr: &Attr) {
        self.out.push(b' ');
        self.out.put(self.names.text(attr.name));
        self.out.put(b"=\"");
    }
}

