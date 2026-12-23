//! Writing a tree as JSON, and compiling a template to a program that does.

use crate::bytes::{Res, model};
use crate::keys::{Keys, end_key, is_numbered, put_key};
use crate::names::{DATA, EVENT_DATA, NAME, NameId, Names, USER_DATA};
use crate::out::{Out, Span};
use crate::program::{
    Children, Constraint, Op, Part, Program, Walk, bail, children_all_depend, classify, compile,
    has_hole_in_attrs, is_hole, is_text, predefined_entity,
};
use crate::text::{self, Mode};
use crate::tree::{Attr, Budget, Element, MAX_DEPTH, Node, Tree};
use crate::value::Value;

/// Writes the record `tree` as an object with its root element as the only member.
pub fn write(
    tree: &Tree,
    names: &Names,
    data: &[u8],
    budget: &mut Budget,
    out: &mut Out,
) -> Res<()> {
    let mut walk = Walk::new(tree, names, data, out, budget);
    let root = tree.element(tree.root);
    walk.visit(root)?;
    walk.out.push(b'{');
    put_key(walk.out, names.text(root.name), 0);
    walk.json_element(root, false, 0)?;
    walk.out.push(b'}');
    walk.check_size()
}

/// Compiles the template `tree`. Only a record's own is written with the key of its element.
pub fn compile_template(
    tree: &Tree,
    is_root: bool,
    names: &Names,
    data: &[u8],
) -> Option<Program> {
    compile(tree, names, data, |walk| {
        let root = tree.element(tree.root);
        if is_root {
            walk.out.push(b'{');
            put_key(walk.out, names.text(root.name), 0);
        }
        walk.json_compile(root, is_container(root.name))?;
        if is_root {
            walk.out.push(b'}');
        }
        Ok(())
    })
}

/// Whether the elements named `Data` in it are written by the names in their attributes.
fn is_container(name: NameId) -> bool {
    name == EVENT_DATA || name == USER_DATA
}

/// How a named `Data` is written.
enum Named {
    /// As a member of that name.
    Member(Span),
    /// Not at all: it has neither a name nor text.
    Nothing,
    /// As any other element.
    Element,
}

/// What the members of an object so far are to the next one.
#[derive(Default)]
struct Members {
    /// Whether there is one.
    certain: bool,
    /// Whether there may be one, which depends on the values.
    possible: bool,
}

/// The `Name` attribute's value, as a range of the tree's nodes.
fn data_name(tree: &Tree, data: &Element) -> Option<Span> {
    let name = tree.attrs(data).iter().find(|attr| attr.name == NAME)?;
    Some(name.value)
}

/// Whether two nodes are written the same because they are the same.
fn same(a: &Node, b: &Node, data: &[u8]) -> bool {
    match (a, b) {
        (Node::Value(a), Node::Value(b)) | (Node::CData(a), Node::CData(b)) => {
            a.same_text(b, data)
        }
        (Node::PiData(a), Node::PiData(b)) => a.same_text(b, data),
        (Node::PiTarget(a), Node::PiTarget(b)) => a == b,
        (Node::Entity(a), Node::Entity(b)) => a == b,
        (Node::CharRef(a), Node::CharRef(b)) => a == b,
        (Node::Element(a), Node::Element(b)) => a == b,
        (Node::Hole { id: a, optional: x }, Node::Hole { id: b, optional: y }) => a == b && x == y,
        _ => false,
    }
}

impl Walk<'_> {
    fn is_text(&self, node: &Node) -> bool {
        matches!(node, Node::Hole { .. }) || is_text(node, self.data)
    }

    fn has_text(&mut self, nodes: Span) -> bool {
        self.charge((nodes.end - nodes.start) as usize);
        let nodes = nodes.of(&self.tree.nodes);
        nodes.iter().any(|node| self.is_text(node))
    }

    fn has_attr_text(&mut self, element: &Element) -> bool {
        let tree = self.tree;
        for attr in tree.attrs(element) {
            if self.has_text(attr.value) {
                return true;
            }
        }
        false
    }

    fn has_kid_text(&self, element: &Element) -> bool {
        let kids = self.tree.kids(element);
        kids.iter().any(|node| self.is_text(node))
    }

    fn same_name(&self, a: Span, b: Span) -> bool {
        let (a, b) = (a.of(&self.tree.nodes), b.of(&self.tree.nodes));
        if a.len() != b.len() {
            return false;
        }
        for i in 0..a.len() {
            if !same(&a[i], &b[i], self.data) {
                return false;
            }
        }
        true
    }

    /// Writes an element's value: null, a number, a string, or an object.
    fn json_element(&mut self, element: &Element, container: bool, depth: usize) -> Res<()> {
        let has_text = self.has_kid_text(element);
        let has_attrs = self.has_attr_text(element);
        if !element.has_element && !has_attrs {
            return self.json_content(element, b"null");
        }
        self.json_object(element, container, has_attrs, has_text, depth)
    }

    /// Writes the value of a `Data`, whose name was written before it.
    fn json_data(&mut self, element: &Element, depth: usize) -> Res<()> {
        if element.has_element {
            let has_text = self.has_kid_text(element);
            return self.json_object(element, false, false, has_text, depth);
        }
        self.json_content(element, b"\"\"")
    }

    /// Writes the text of an element that has no element in it, or `empty`.
    fn json_content(&mut self, element: &Element, empty: &[u8]) -> Res<()> {
        if !self.has_kid_text(element) {
            self.out.put(empty);
            return Ok(());
        }
        self.json_text(self.tree.kids(element), false)
    }

    /// Writes nodes as a string, or as a number if they are one. `in_object` is for the text
    /// of an object, where elements and empty values between don't count.
    fn json_text(&mut self, nodes: &[Node], in_object: bool) -> Res<()> {
        if let Some(value) = self.json_bare(nodes, in_object)? {
            value.write(self.data, self.out, Mode::Json);
            return Ok(());
        }
        self.out.push(b'"');
        self.json_string(nodes, in_object)?;
        self.out.push(b'"');
        Ok(())
    }

    /// The one value among `nodes`, if it is written without quotes.
    fn json_bare(&self, nodes: &[Node], in_object: bool) -> Res<Option<Value>> {
        let mut single = None;
        for node in nodes {
            match node {
                Node::Element(_) if in_object => {}
                Node::Element(_) => return Ok(None),
                Node::Hole { .. } if in_object => return model("a substitution outside a template"),
                Node::Hole { .. } | Node::CharRef(_) | Node::Entity(_) => return Ok(None),
                Node::PiTarget(_) | Node::PiData(_) if in_object => {}
                Node::Value(value) if in_object && value.is_empty(self.data) => {}
                Node::CData(value) if in_object && value.is_empty(self.data) => {}
                node => {
                    if single.is_some() {
                        return Ok(None);
                    }
                    single = Some(node);
                }
            }
        }
        match single {
            Some(Node::Value(value)) if value.is_bare() => Ok(Some(*value)),
            _ => Ok(None),
        }
    }

    fn json_string(&mut self, nodes: &[Node], in_object: bool) -> Res<()> {
        for node in nodes {
            self.check_size()?;
            match node {
                Node::Value(value) | Node::CData(value) => {
                    value.write(self.data, self.out, Mode::Json);
                }
                Node::CharRef(code) => {
                    let code = match *code {
                        0xd800..=0xdfff => 0xfffd,
                        code => code as u32,
                    };
                    text::one_character(self.out, code, Mode::Json);
                }
                Node::Entity(name) => {
                    let name = self.names.text(*name);
                    if let Some(byte) = predefined_entity(name) {
                        text::one_character(self.out, byte as u32, Mode::Json);
                    } else {
                        self.out.push(b'&');
                        self.out.put(name);
                        self.out.push(b';');
                    }
                }
                Node::PiTarget(_) | Node::PiData(_) => {}
                Node::Hole { .. } => return model("a substitution outside a template"),
                Node::Element(_) if in_object => {}
                Node::Element(_) => return model("an element in text"),
            }
        }
        Ok(())
    }

    /// Writes the `#attributes` member. Attributes with no text aren't in it.
    fn json_attrs(&mut self, attrs: &[Attr]) -> Res<()> {
        self.out.put(b"\"#attributes\":{");
        let mut first = true;
        for attr in attrs {
            if !self.has_text(attr.value) {
                continue;
            }
            if !first {
                self.check_size()?;
                self.out.push(b',');
            }
            first = false;
            self.json_attr(attr)?;
        }
        self.out.push(b'}');
        Ok(())
    }

    fn json_attr(&mut self, attr: &Attr) -> Res<()> {
        put_key(self.out, self.names.text(attr.name), 0);
        self.json_text(self.tree.value(attr), false)
    }

    /// Whether a `Data` in `element` has a name.
    fn has_named_data(&mut self, element: &Element) -> bool {
        let tree = self.tree;
        for kid in tree.kids(element) {
            if let Node::Element(id) = kid {
                let child = tree.element(*id);
                if child.name == DATA
                    && let Some(name) = data_name(tree, child)
                    && self.has_text(name)
                {
                    return true;
                }
            }
        }
        false
    }

    fn json_object(
        &mut self,
        element: &Element,
        container: bool,
        has_attrs: bool,
        has_text: bool,
        depth: usize,
    ) -> Res<()> {
        let tree = self.tree;
        let kids = tree.kids(element);
        if depth >= MAX_DEPTH && element.has_element {
            return model("elements nested too deeply");
        }
        let flat = container && self.has_named_data(element);
        let mut keys = Keys::new();
        self.out.push(b'{');
        let mut wrote = false;
        if has_attrs {
            self.json_attrs(tree.attrs(element))?;
            wrote = true;
            keys.next(b"#attributes");
        }
        if has_text {
            if wrote {
                self.out.push(b',');
            }
            wrote = true;
            keys.next(b"#text");
            self.out.put(b"\"#text\":");
            self.json_text(kids, true)?;
        }

        let mut wrote_data = false;
        // How many of the next elements were written with the one before.
        let mut skip = 0;
        for (at, kid) in kids.iter().enumerate() {
            let Node::Element(id) = kid else { continue };
            let child = tree.element(*id);
            self.visit(child)?;
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if container && child.name == DATA {
                if !flat {
                    if !wrote_data {
                        wrote_data = true;
                        if wrote {
                            self.out.push(b',');
                        }
                        wrote = true;
                        self.json_positional(element, depth + 1)?;
                    }
                    continue;
                }
                match self.json_named(child) {
                    Named::Nothing => continue,
                    Named::Member(name) => {
                        if wrote {
                            self.out.push(b',');
                        }
                        wrote = true;
                        let run = self.data_run(name, &kids[at + 1..]);
                        skip = run - 1;
                        self.json_data_key(name, &mut keys)?;
                        self.json_run(child, &kids[at + 1..], run, depth + 1)?;
                        continue;
                    }
                    Named::Element => {}
                }
            }
            if wrote {
                self.out.push(b',');
            }
            wrote = true;
            let name = self.names.text(child.name);
            put_key(self.out, name, keys.next(name));
            self.json_element(child, is_container(child.name), depth + 1)?;
        }
        self.out.push(b'}');
        Ok(())
    }

    /// Writes a key that is the text of a `Name`, and gives its number.
    fn json_data_key(&mut self, name: Span, keys: &mut Keys) -> Res<u32> {
        self.out.push(b'"');
        let start = self.out.len();
        self.json_string(name.of(&self.tree.nodes), false)?;
        let number = keys.next(&self.out.bytes()[start..]);
        end_key(self.out, number);
        Ok(number)
    }

    fn json_named(&mut self, data: &Element) -> Named {
        if let Some(name) = data_name(self.tree, data)
            && self.has_text(name)
        {
            return if self.has_other_attrs(data) {
                Named::Element
            } else {
                Named::Member(name)
            };
        }
        if !self.has_attr_text(data) && !self.has_kid_text(data) && !data.has_element {
            return Named::Nothing;
        }
        Named::Element
    }

    /// Whether an attribute besides the name has text.
    fn has_other_attrs(&self, data: &Element) -> bool {
        self.tree.attrs(data).iter().any(|attr| {
            attr.name != NAME && self.tree.value(attr).iter().any(|node| self.is_text(node))
        })
    }

    /// How many `Data` in a row have this name, when `following` is after the first.
    fn data_run(&self, name: Span, following: &[Node]) -> usize {
        let mut run = 1;
        for node in following {
            let Node::Element(id) = node else { continue };
            let next = self.tree.element(*id);
            let is_same = next.name == DATA
                && match data_name(self.tree, next) {
                    Some(other) => self.same_name(name, other),
                    None => false,
                }
                && !self.has_other_attrs(next);
            if !is_same {
                break;
            }
            run += 1;
        }
        run
    }

    /// Writes the value of a `Data`, or an array of the values of a run of them.
    fn json_run(
        &mut self,
        first: &Element,
        following: &[Node],
        run: usize,
        depth: usize,
    ) -> Res<()> {
        if run == 1 {
            return self.json_data(first, depth);
        }
        let tree = self.tree;
        self.out.push(b'[');
        self.json_data(first, depth)?;
        let mut left = run - 1;
        for node in following {
            if left == 0 {
                break;
            }
            let Node::Element(id) = node else { continue };
            left -= 1;
            self.check_size()?;
            self.out.push(b',');
            self.json_data(tree.element(*id), depth)?;
        }
        self.out.push(b']');
        Ok(())
    }

    /// Writes the member for all the `Data` of an element, none of which has a name.
    fn json_positional(&mut self, element: &Element, depth: usize) -> Res<()> {
        let tree = self.tree;
        let all = self.data_kids(element);
        self.out.put(b"\"Data\":{\"#text\":");
        if all.len() == 1 {
            self.json_data(tree.element(all[0]), depth)?;
        } else {
            self.out.push(b'[');
            for i in 0..all.len() {
                self.check_size()?;
                if i > 0 {
                    self.out.push(b',');
                }
                self.json_data(tree.element(all[i]), depth)?;
            }
            self.out.push(b']');
        }
        self.out.push(b'}');
        Ok(())
    }

    fn data_kids(&self, element: &Element) -> Vec<u32> {
        let mut all = Vec::new();
        for kid in self.tree.kids(element) {
            if let Node::Element(id) = kid
                && self.tree.element(*id).name == DATA
            {
                all.push(*id);
            }
        }
        all
    }
}

// Compiling

impl Walk<'_> {
    /// Whether the values decide how `element` is written.
    fn varies(&self, element: &Element) -> bool {
        if has_hole_in_attrs(self.tree, element) {
            return true;
        }
        self.tree.kids(element).iter().any(|kid| match kid {
            Node::Hole { .. } => true,
            Node::Element(id) => {
                let child = self.tree.element(*id);
                child.dependency().is_some() || self.varies(child)
            }
            _ => false,
        })
    }

    fn json_compile(&mut self, element: &Element, container: bool) -> Res<()> {
        if !self.varies(element) {
            return self.json_element(element, container, 0);
        }
        let holes = has_hole_in_attrs(self.tree, element);
        match classify(self.tree, element, self.data) {
            Children::Hole { slot } => {
                let has_attrs = self.tree.attrs(element).iter().any(|attr| {
                    let value = self.tree.value(attr);
                    !value.iter().any(is_hole) && value.iter().any(|node| is_text(node, self.data))
                });
                if holes || has_attrs {
                    return self.json_compile_attrs(element, Some(slot));
                }
                if container {
                    return bail();
                }
                self.flush();
                self.out.put(b"null");
                self.leaf(slot);
                Ok(())
            }
            Children::Empty if holes => self.json_compile_attrs(element, None),
            Children::Lines => self.json_compile_object(element, container),
            _ => bail(),
        }
    }

    /// Adds the step for one value, whose form for an empty one was just written.
    fn leaf(&mut self, slot: u16) {
        let empty = self.take_run();
        self.program.elem_slots.push((slot, 0));
        let mut prefix = Span::EMPTY;
        if let Some(Op::Lit(last)) = self.program.ops.last() {
            prefix = *last;
            self.program.ops.pop();
        }
        self.push(Op::LeafVal {
            slot,
            dependent: false,
            prefix,
            empty,
        });
    }

    fn json_compile_attrs(&mut self, element: &Element, content: Option<u16>) -> Res<()> {
        self.flush();
        let tree = self.tree;
        let from = self.program.parts.len();
        for attr in tree.attrs(element) {
            self.check_size()?;
            let value = tree.value(attr);
            if let [Node::Hole { id, .. }] = value {
                put_key(self.out, self.names.text(attr.name), 0);
                let key = self.take_run();
                self.program.constraints.push(Constraint {
                    slot: *id,
                    element: false,
                });
                self.program.parts.push(Part::Value { key, slot: *id });
            } else if value.iter().any(is_hole) {
                return bail();
            } else if value.iter().any(|node| is_text(node, self.data)) {
                self.json_attr(attr)?;
                let member = self.take_run();
                self.program.parts.push(Part::Literal(member));
            }
        }
        if let Some(slot) = content {
            self.program.constraints.push(Constraint {
                slot,
                element: false,
            });
        }
        let parts = Span::new(from, self.program.parts.len());
        self.push(Op::Elem { parts, content });
        Ok(())
    }

    /// Writes what goes before a member, which `dependent` ones may be left out after.
    fn comma(&mut self, members: &mut Members, dependent: bool) {
        if members.certain {
            self.out.push(b',');
        } else if members.possible {
            self.flush();
            self.push(Op::Comma);
        }
        if dependent {
            members.possible = true;
        } else {
            members.certain = true;
        }
    }

    fn json_compile_object(&mut self, element: &Element, container: bool) -> Res<()> {
        let tree = self.tree;
        let kids = tree.kids(element);
        if has_hole_in_attrs(tree, element) {
            return bail();
        }
        let has_attrs = self.has_attr_text(element);
        let mut left_out = None;
        if children_all_depend(tree, element)? && !has_attrs {
            left_out = Some(self.open_guard());
        }
        self.out.push(b'{');
        let mut members = Members::default();
        if has_attrs {
            self.json_attrs(tree.attrs(element))?;
            members.certain = true;
        }

        let mut flat = false;
        let mut dependent_data = false;
        let mut positional = Vec::new();
        if container {
            for id in self.data_kids(element) {
                let child = tree.element(id);
                dependent_data |= child.dependency().is_some();
                if let Some(name) = data_name(tree, child) {
                    let name = name.of(&tree.nodes);
                    if name.iter().any(is_hole) {
                        return bail();
                    }
                    flat |= name.iter().any(|node| is_text(node, self.data));
                }
                positional.push(id);
            }
        }
        // Leaving one `Data` out would change how the others are written.
        if dependent_data && (flat || positional.len() > 1) {
            return bail();
        }

        let mut keys = Keys::new();
        if has_attrs {
            keys.next(b"#attributes");
        }
        let mut data_names: Vec<(Span, u32)> = Vec::new();
        // The names of the elements before, how many had each, and whether one was dependent.
        let mut names: Vec<(NameId, u32, bool)> = Vec::new();
        let mut wrote_data = false;
        let mut has_slot = false;
        for (at, kid) in kids.iter().enumerate() {
            self.check_size()?;
            match *kid {
                Node::Element(id) => {
                    // An element after an embedded one might need a number, or no comma.
                    if has_slot {
                        return bail();
                    }
                    let child = tree.element(id);
                    let dependency = child.dependency();
                    if container && child.name == DATA {
                        if flat {
                            let following = &kids[at + 1..];
                            self.json_compile_named(
                                child,
                                following,
                                &mut members,
                                &mut keys,
                                &mut data_names,
                            )?;
                        } else if !wrote_data {
                            wrote_data = true;
                            let guard = dependency.map(|slot| (self.open_guard(), slot));
                            self.comma(&mut members, dependency.is_some());
                            self.json_compile_positional(&positional)?;
                            if let Some((guard, slot)) = guard {
                                self.close_depends(guard, slot);
                            }
                        }
                        continue;
                    }

                    let mut number = 0;
                    let mut known = false;
                    for entry in &mut names {
                        if entry.0 == child.name {
                            number = entry.1;
                            // The number would depend on whether the others are there.
                            if entry.2 || dependency.is_some() {
                                return bail();
                            }
                            entry.1 += 1;
                            known = true;
                        }
                    }
                    if !known {
                        names.push((child.name, 1, dependency.is_some()));
                    }
                    let name = self.names.text(child.name);
                    if keys.next(name) != number {
                        return bail();
                    }
                    let guard = dependency.map(|slot| (self.open_guard(), slot));
                    self.comma(&mut members, dependency.is_some());
                    put_key(self.out, name, number);
                    self.json_compile(child, is_container(child.name))?;
                    if let Some((guard, slot)) = guard {
                        self.close_depends(guard, slot);
                    }
                }
                Node::Hole { id, .. } => {
                    if has_slot || members.possible || flat {
                        return bail();
                    }
                    let from = self.program.names.len();
                    for &(name, count, _) in &names {
                        if count > 1 || is_numbered(self.names.text(name)) {
                            return bail();
                        }
                        self.program.names.push((name, count));
                    }
                    let names = Span::new(from, self.program.names.len());
                    self.flush();
                    self.program.constraints.push(Constraint {
                        slot: id,
                        element: true,
                    });
                    self.program.elem_slots.push((id, 0));
                    self.push(Op::SlotChild {
                        slot: id,
                        names,
                        lead_comma: members.certain,
                    });
                    has_slot = true;
                }
                node => {
                    if is_text(&node, self.data) {
                        return bail();
                    }
                }
            }
        }
        self.out.push(b'}');
        if let Some(guard) = left_out {
            self.flush();
            self.out.put(b"null");
            let empty = self.take_run();
            self.close_left_out(guard, element, empty);
        }
        Ok(())
    }

    fn json_compile_named(
        &mut self,
        child: &Element,
        following: &[Node],
        members: &mut Members,
        keys: &mut Keys,
        data_names: &mut Vec<(Span, u32)>,
    ) -> Res<()> {
        let tree = self.tree;
        let name = data_name(tree, child);
        let name = name.filter(|name| {
            let nodes = name.of(&tree.nodes);
            nodes.iter().any(|node| is_text(node, self.data))
        });
        let Some(name) = name else {
            if child.attrs.is_empty() && child.kids.is_empty() {
                return Ok(());
            }
            return bail();
        };
        if tree.attrs(child).len() > 1 || self.data_run(name, following) > 1 {
            return bail();
        }
        self.comma(members, false);
        let number = self.json_data_key(name, keys)?;
        let mut before = 0;
        let mut known = false;
        for entry in data_names.iter_mut() {
            if self.same_name(entry.0, name) {
                before = entry.1;
                entry.1 += 1;
                known = true;
                break;
            }
        }
        if !known {
            data_names.push((name, 1));
        }
        if number != before {
            return bail();
        }
        self.json_compile_data(child, false)
    }

    fn json_compile_positional(&mut self, all: &[u32]) -> Res<()> {
        let tree = self.tree;
        self.out.put(b"\"Data\":{\"#text\":");
        if all.len() == 1 {
            self.json_compile_data(tree.element(all[0]), true)?;
        } else {
            self.out.push(b'[');
            for i in 0..all.len() {
                self.check_size()?;
                if i > 0 {
                    self.out.push(b',');
                }
                self.json_compile_data(tree.element(all[i]), false)?;
            }
            self.out.push(b']');
        }
        self.out.push(b'}');
        Ok(())
    }

    fn json_compile_data(&mut self, element: &Element, expand: bool) -> Res<()> {
        if !self.varies(element) {
            return self.json_data(element, 0);
        }
        let [Node::Hole { id, .. }] = self.tree.kids(element) else {
            return bail();
        };
        self.flush();
        self.out.put(b"\"\"");
        if expand {
            self.program.expand_slots.push(*id);
        }
        self.leaf(*id);
        Ok(())
    }
}
