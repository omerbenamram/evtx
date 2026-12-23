//! Records and template definitions as trees, and the walk over the tokens that builds them.

use crate::bytes::{Cursor, Res, fail, model, u32_at};
use crate::names::{EVENT, NameId, Names};
use crate::out::Span;
use crate::value::{Value, known, ty};

/// The most nodes that one record may be built from.
pub const MAX_NODES: usize = 1 << 18;
/// How deep elements may be nested.
pub const MAX_DEPTH: usize = 512;
/// How deep documents may be embedded in one another.
const MAX_NESTING: usize = 64;
/// Substitutions from this number on always count as used twice.
const MAX_SUBSTITUTIONS: usize = 4096;

/// Stands for no dependency.
const NONE: u32 = u32::MAX;

/// What an element or an attribute's value holds.
#[derive(Clone, Copy, Debug)]
pub enum Node {
    Element(u32),
    Value(Value),
    /// The text of a CDATA section.
    CData(Value),
    PiTarget(NameId),
    PiData(Value),
    CharRef(u16),
    Entity(NameId),
    /// Where a template puts one of its instance's values.
    Hole {
        id: u16,
        optional: bool,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct Attr {
    pub name: NameId,
    /// In the tree's `nodes`, and never empty.
    pub value: Span,
}

#[derive(Clone, Copy, Debug)]
pub struct Element {
    pub name: NameId,
    /// The value that must not be NULL for the element to be there, if it isn't `NONE`.
    dependency: u32,
    pub attrs: Span,
    /// In the tree's `nodes`.
    pub kids: Span,
    pub has_element: bool,
    pub self_closing: bool,
}

impl Element {
    pub fn dependency(&self) -> Option<u16> {
        (self.dependency != NONE).then_some(self.dependency as u16)
    }
}

/// Elements in lists, each after the ones in it.
pub struct Tree {
    pub elements: Vec<Element>,
    pub attrs: Vec<Attr>,
    pub nodes: Vec<Node>,
    pub root: u32,
    /// Whether an element may be the child of two others.
    pub shared: bool,
    /// Whether a document in it, that isn't one of an instance's values, had elements.
    pub spliced: bool,
    /// The elements of `BUILT` values, and of fragments.
    pub roots: Vec<u32>,
    /// The children so far of the elements that are open.
    pending: Vec<Node>,
    /// The elements that are open, and where the children of each start in `pending`.
    open: Vec<(Element, u32)>,
    /// The attributes of the start tag that is being read, and the value of the last one.
    start_attrs: Vec<Attr>,
    value: Vec<Node>,
}

impl Tree {
    pub fn new() -> Tree {
        Tree {
            elements: Vec::new(),
            attrs: Vec::new(),
            nodes: Vec::new(),
            root: 0,
            shared: false,
            spliced: false,
            roots: Vec::new(),
            pending: Vec::new(),
            open: Vec::new(),
            start_attrs: Vec::new(),
            value: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.elements.clear();
        self.attrs.clear();
        self.nodes.clear();
        self.root = 0;
        self.shared = false;
        self.spliced = false;
        self.roots.clear();
        self.pending.clear();
        self.open.clear();
        self.start_attrs.clear();
        self.value.clear();
    }

    #[inline(always)]
    pub fn element(&self, id: u32) -> &Element {
        &self.elements[id as usize]
    }

    #[inline(always)]
    pub fn attrs(&self, element: &Element) -> &[Attr] {
        element.attrs.of(&self.attrs)
    }

    #[inline(always)]
    pub fn kids(&self, element: &Element) -> &[Node] {
        element.kids.of(&self.nodes)
    }

    #[inline(always)]
    pub fn value(&self, attr: &Attr) -> &[Node] {
        attr.value.of(&self.nodes)
    }

    fn add(&mut self, element: Element) -> u32 {
        self.elements.push(element);
        self.elements.len() as u32 - 1
    }

    /// Makes the pending nodes from `start` on the children of a new element.
    fn close(&mut self, mut element: Element, start: u32) -> u32 {
        let from = self.nodes.len();
        for at in start as usize..self.pending.len() {
            let node = self.pending[at];
            element.has_element |= matches!(node, Node::Element(_));
            self.nodes.push(node);
        }
        self.pending.truncate(start as usize);
        element.kids = Span::new(from, self.nodes.len());
        self.add(element)
    }

    /// Ends the start tag's current attribute. One that got no value isn't an attribute.
    fn end_attr(&mut self, name: Option<NameId>) {
        if let Some(name) = name
            && !self.value.is_empty()
        {
            let from = self.nodes.len();
            for at in 0..self.value.len() {
                let node = self.value[at];
                self.nodes.push(node);
            }
            self.value.clear();
            let value = Span::new(from, self.nodes.len());
            self.start_attrs.push(Attr { name, value });
        }
    }

    /// Ends the start tag that `start` is.
    fn end_start(&mut self, start: StartTag) -> Element {
        self.end_attr(start.attr);
        let from = self.attrs.len();
        for at in 0..self.start_attrs.len() {
            let attr = self.start_attrs[at];
            self.attrs.push(attr);
        }
        self.start_attrs.clear();
        Element {
            name: start.name,
            dependency: start.dependency,
            attrs: Span::new(from, self.attrs.len()),
            kids: Span::EMPTY,
            has_element: false,
            self_closing: false,
        }
    }

    /// How many nodes an element is made of, without what its children are made of.
    pub fn count(&self, element: &Element) -> usize {
        let mut nodes = 1 + self.attrs(element).len() + self.kids(element).len();
        for attr in self.attrs(element) {
            nodes += self.value(attr).len();
        }
        nodes
    }
}

/// How many more nodes the record may take.
#[derive(Clone, Copy)]
pub struct Budget {
    pub nodes: usize,
}

impl Budget {
    pub fn full() -> Budget {
        Budget { nodes: MAX_NODES }
    }

    pub fn spent(&self) -> usize {
        MAX_NODES - self.nodes
    }

    pub fn spend(&mut self, nodes: usize) -> Res<()> {
        if nodes > self.nodes {
            return model("the record has too many nodes");
        }
        self.nodes -= nodes;
        Ok(())
    }
}

/// A template definition's tree, and what a use of it needs to know.
pub struct Template {
    offset: u32,
    pub tree: Tree,
    nodes: usize,
    /// Whether it uses a value twice.
    reuses_value: bool,
    has_literal_array: bool,
    /// The names it refers to: where each is in the chunk, and which one it is there.
    pub names: Vec<(u32, NameId)>,
}

/// A start tag that is being read.
#[derive(Clone, Copy)]
struct StartTag {
    name: NameId,
    dependency: u32,
    attr: Option<NameId>,
}

/// The elements that aren't in another one, of a stream of tokens.
struct Roots {
    first: Option<u32>,
    more: Vec<u32>,
}

/// Builds the trees of one chunk's records.
pub struct Builder {
    templates: Vec<Template>,
    /// The values of the instances that are being built, the innermost one's last.
    args: Vec<Value>,
    /// The names that the definition that is being read refers to.
    refs: Vec<(u32, NameId)>,
}

/// The header of a template definition, before the tokens of its body.
pub const DEFINITION: usize = 24;

/// Where the body of the template definition at `offset` is.
pub fn template_body(data: &[u8], offset: u32) -> Res<(usize, usize)> {
    let at = offset as usize;
    let Some(size) = u32_at(data, at + DEFINITION - 4) else {
        return fail("a truncated template definition", at);
    };
    let start = at + DEFINITION;
    if data.len() - start < size as usize {
        return fail("a template definition past the end of the chunk", at);
    }
    Ok((start, size as usize))
}

/// Reads a reference to a name, and passes the name where it follows.
#[inline(always)]
pub fn name_offset(cursor: &mut Cursor) -> Res<u32> {
    let offset = cursor.u32()?;
    if cursor.at == offset as usize {
        cursor.take(6)?;
        let count = cursor.u16()? as usize;
        cursor.go(offset as usize + 10 + count * 2)?;
    }
    Ok(offset)
}

/// Whether tokens that take `consumed` of `bytes` are followed by nothing, or by an end.
pub fn ends(bytes: &[u8], consumed: usize) -> bool {
    match bytes.get(consumed) {
        Some(&token) => token == 0,
        None => true,
    }
}

/// A UTF-16 string after its length.
fn string(cursor: &mut Cursor) -> Res<Value> {
    Value::read(cursor, ty::UTF16, None)
}

/// Reads a template instance after its token: pushes its values, and gives the offset of its
/// template's definition.
fn read_instance(cursor: &mut Cursor, args: &mut Vec<Value>) -> Res<u32> {
    cursor.u8()?;
    cursor.u32()?;
    let definition = cursor.u32()?;
    if cursor.at == definition as usize {
        let (start, size) = template_body(cursor.data, definition)?;
        cursor.go(start + size)?;
    }
    let count = cursor.u32()? as usize;
    let descriptors = cursor.take(count.saturating_mul(4))?;
    for i in 0..count {
        let Some(descriptor) = u32_at(cursor.data, descriptors + i * 4) else {
            return fail("truncated", descriptors);
        };
        if !known((descriptor >> 16) as u8) {
            return fail("a value of an unknown type", descriptors + i * 4);
        }
    }
    for i in 0..count {
        let Some(descriptor) = u32_at(cursor.data, descriptors + i * 4) else {
            return fail("truncated", descriptors);
        };
        args.push(read_arg(
            cursor,
            descriptor as u16,
            (descriptor >> 16) as u8,
        )?);
    }
    Ok(definition)
}

fn read_arg(cursor: &mut Cursor, size: u16, ty: u8) -> Res<Value> {
    let start = cursor.at;
    let end = start + size as usize;
    if ty == ty::NULL {
        cursor.go(end)?;
        return Ok(Value::NULL);
    }
    let value = Value::read(cursor, ty, Some(size))?;
    if cursor.at > end {
        if size != 0 {
            return fail("a value longer than its size", start);
        }
        cursor.go(end)?;
        return Ok(Value::NULL);
    }
    cursor.go(end)?;
    Ok(value)
}

impl Builder {
    pub fn new() -> Builder {
        Builder {
            templates: Vec::new(),
            args: Vec::new(),
            refs: Vec::new(),
        }
    }

    /// Forgets the last chunk's templates.
    pub fn start_chunk(&mut self) {
        self.templates.clear();
    }

    /// Builds the record whose tokens are the `len` bytes at `start`.
    pub fn record(
        &mut self,
        names: &mut Names,
        data: &[u8],
        start: usize,
        len: usize,
        tree: &mut Tree,
        budget: &mut Budget,
    ) -> Res<()> {
        self.args.clear();
        self.refs.clear();
        tree.clear();
        if len == 0 {
            return fail("a record with no tokens", start);
        }
        let mut chunk = Chunk {
            data,
            names,
            builder: self,
            budget,
        };
        let roots = chunk.build(tree, start, len, false, 0)?;
        tree.root = match roots.first {
            Some(root) => root,
            None => tree.add(Element {
                name: EVENT,
                dependency: NONE,
                attrs: Span::EMPTY,
                kids: Span::EMPTY,
                has_element: false,
                self_closing: false,
            }),
        };
        Ok(())
    }

    /// Adds the elements of an embedded document to `tree`, and gives where in its `roots`.
    pub fn fragment(
        &mut self,
        names: &mut Names,
        data: &[u8],
        value: &Value,
        tree: &mut Tree,
        budget: &mut Budget,
    ) -> Res<Span> {
        self.args.clear();
        self.refs.clear();
        let mut chunk = Chunk {
            data,
            names,
            builder: self,
            budget,
        };
        let roots = chunk.build(tree, value.off as usize, value.len as usize, false, 0)?;
        let from = tree.roots.len();
        if let Some(first) = roots.first {
            tree.roots.push(first);
            tree.roots.extend_from_slice(&roots.more);
        }
        Ok(Span::new(from, tree.roots.len()))
    }

    /// The template whose definition is at `offset`.
    pub fn template(
        &mut self,
        names: &mut Names,
        data: &[u8],
        offset: u32,
        budget: &mut Budget,
    ) -> Res<&Template> {
        let mut chunk = Chunk {
            data,
            names,
            builder: self,
            budget,
        };
        let at = chunk.template(offset, 0)?;
        Ok(&self.templates[at])
    }
}

/// What a walk over tokens needs besides the tree it builds.
struct Chunk<'a> {
    data: &'a [u8],
    names: &'a mut Names,
    builder: &'a mut Builder,
    budget: &'a mut Budget,
}

impl Chunk<'_> {
    fn template(&mut self, offset: u32, depth: usize) -> Res<usize> {
        for at in 0..self.builder.templates.len() {
            if self.builder.templates[at].offset == offset {
                return Ok(at);
            }
        }
        let (start, size) = template_body(self.data, offset)?;
        if size == 0 {
            return fail("an empty template definition", start);
        }
        let mut tree = Tree::new();
        // A definition can be read while another one is, for an instance in a document in it.
        let outer = std::mem::take(&mut self.builder.refs);
        let roots = self.build(&mut tree, start, size, true, depth);
        let names = std::mem::replace(&mut self.builder.refs, outer);
        let roots = roots?;
        let Some(root) = roots.first else {
            return fail("a template definition with no element", start);
        };
        if !roots.more.is_empty() {
            return fail("a template definition with two root elements", start);
        }
        tree.root = root;
        let template = Template::new(offset, tree, names)?;
        self.builder.templates.push(template);
        Ok(self.builder.templates.len() - 1)
    }

    /// The name that a token refers to.
    fn name(&mut self, offset: u32, in_definition: bool) -> Res<NameId> {
        let name = self.names.at(self.data, offset)?;
        if in_definition {
            self.builder.refs.push((offset, name));
        }
        Ok(name)
    }

    /// Adds the elements of the `len` bytes of tokens at `start` to `tree`.
    fn build(
        &mut self,
        tree: &mut Tree,
        start: usize,
        len: usize,
        in_definition: bool,
        depth: usize,
    ) -> Res<Roots> {
        if depth > MAX_NESTING {
            return fail("documents embedded too deeply", start);
        }
        let mut roots = Roots {
            first: None,
            more: Vec::new(),
        };
        // The elements that this stream opened are the ones after these.
        let base = tree.open.len();
        let mut tag: Option<StartTag> = None;
        let mut cursor = Cursor::new(self.data, start)?;
        let end = start + len;
        while cursor.at < end {
            let at = cursor.at;
            let token = cursor.u8()?;
            let node = match token {
                0x00 => break,
                0x01 | 0x41 => {
                    let mut dependency = NONE;
                    if in_definition {
                        let id = cursor.u16()?;
                        if id != 0xffff {
                            dependency = id as u32;
                        }
                    }
                    cursor.u32()?;
                    let name = name_offset(&mut cursor)?;
                    if token == 0x41 {
                        cursor.u32()?;
                    }
                    if tag.is_some() {
                        return fail("a start tag in a start tag", at);
                    }
                    let name = self.name(name, in_definition)?;
                    tag = Some(StartTag {
                        name,
                        dependency,
                        attr: None,
                    });
                    continue;
                }
                0x02 => {
                    if tree.open.len() - base >= MAX_DEPTH {
                        return fail("elements nested too deeply", at);
                    }
                    let Some(start) = tag.take() else {
                        return fail("the end of a start tag outside one", at);
                    };
                    let element = tree.end_start(start);
                    tree.open.push((element, tree.pending.len() as u32));
                    continue;
                }
                0x03 => {
                    let Some(start) = tag.take() else {
                        return fail("the end of an empty element outside one", at);
                    };
                    let mut element = tree.end_start(start);
                    element.self_closing = true;
                    let id = tree.add(element);
                    attach(tree, base, &mut roots, id);
                    continue;
                }
                0x04 => {
                    if tree.open.len() == base {
                        return fail("an end tag with no start tag", at);
                    }
                    let Some((element, pending)) = tree.open.pop() else {
                        return fail("an end tag with no start tag", at);
                    };
                    let id = tree.close(element, pending);
                    attach(tree, base, &mut roots, id);
                    continue;
                }
                0x05 | 0x45 => {
                    let ty = cursor.u8()?;
                    let value = Value::read(&mut cursor, ty, None)?;
                    if value.ty == ty::BINXML {
                        if tag.is_some() {
                            return fail("a document in an attribute", at);
                        }
                        if value.len != 0 {
                            tree.spliced = true;
                            let inner = self.build(
                                tree,
                                value.off as usize,
                                value.len as usize,
                                false,
                                depth + 1,
                            )?;
                            if let Some(first) = inner.first {
                                attach(tree, base, &mut roots, first);
                            }
                            for id in inner.more {
                                attach(tree, base, &mut roots, id);
                            }
                        }
                        continue;
                    }
                    Node::Value(value)
                }
                0x06 | 0x46 => {
                    let name = name_offset(&mut cursor)?;
                    let name = self.name(name, in_definition)?;
                    let Some(start) = tag.as_mut() else {
                        return fail("an attribute outside a start tag", at);
                    };
                    tree.end_attr(start.attr);
                    start.attr = Some(name);
                    continue;
                }
                0x07 | 0x47 => Node::CData(string(&mut cursor)?),
                0x08 | 0x48 => Node::CharRef(cursor.u16()?),
                0x09 | 0x49 => {
                    let name = name_offset(&mut cursor)?;
                    Node::Entity(self.name(name, in_definition)?)
                }
                0x0a => {
                    let name = name_offset(&mut cursor)?;
                    Node::PiTarget(self.name(name, in_definition)?)
                }
                0x0b => Node::PiData(string(&mut cursor)?),
                0x0c => {
                    if in_definition || tag.is_some() {
                        return fail("a template instance out of place", at);
                    }
                    let id = self.instance(tree, &mut cursor, depth)?;
                    attach(tree, base, &mut roots, id);
                    continue;
                }
                0x0d | 0x0e => {
                    let id = cursor.u16()?;
                    let ty = cursor.u8()?;
                    if !known(ty) || !in_definition {
                        return fail("a substitution out of place", at);
                    }
                    Node::Hole {
                        id,
                        optional: token == 0x0e,
                    }
                }
                0x0f => {
                    cursor.take(3)?;
                    continue;
                }
                _ => return fail("an unknown token", at),
            };
            if let Some(start) = &tag {
                if start.attr.is_some() {
                    tree.value.push(node);
                }
            } else if tree.open.len() > base {
                tree.pending.push(node);
            } else {
                return fail("a value outside an element", at);
            }
        }
        if tag.is_some() || tree.open.len() > base {
            return fail("an element without an end", start);
        }
        Ok(roots)
    }

    /// Builds the template instance at `cursor`, after its token.
    fn instance(&mut self, tree: &mut Tree, cursor: &mut Cursor, depth: usize) -> Res<u32> {
        let base = self.builder.args.len();
        let definition = read_instance(cursor, &mut self.builder.args)?;
        let template = self.template(definition, depth)?;
        for at in base..self.builder.args.len() {
            let arg = self.builder.args[at];
            if arg.ty != ty::BINXML {
                continue;
            }
            let mut built = Value::NULL;
            if arg.len != 0 {
                let (start, len) = (arg.off as usize, arg.len as usize);
                let inner = self.build(tree, start, len, false, depth + 1)?;
                if let Some(first) = inner.first {
                    let from = tree.roots.len();
                    tree.roots.push(first);
                    tree.roots.extend_from_slice(&inner.more);
                    built = Value {
                        ty: ty::BUILT,
                        off: from as u32,
                        len: (tree.roots.len() - from) as u32,
                    };
                }
            }
            self.builder.args[at] = built;
        }
        let template = &self.builder.templates[template];
        self.budget.spend(template.nodes)?;
        tree.shared |= template.reuses_value;
        let mut resolver = Resolver {
            data: self.data,
            template: &template.tree,
            args: &self.builder.args[base..],
            tree,
            budget: self.budget,
        };
        let (root, _) = resolver.resolve(template.tree.root)?;
        self.builder.args.truncate(base);
        Ok(root)
    }
}

/// Puts a finished element into the one that is open, or among the roots.
fn attach(tree: &mut Tree, base: usize, roots: &mut Roots, id: u32) {
    if tree.open.len() > base {
        tree.pending.push(Node::Element(id));
    } else if roots.first.is_none() {
        roots.first = Some(id);
    } else {
        roots.more.push(id);
    }
}

/// Copies a template's elements into a record's tree, with an instance's values in the holes.
struct Resolver<'a> {
    data: &'a [u8],
    template: &'a Tree,
    args: &'a [Value],
    tree: &'a mut Tree,
    budget: &'a mut Budget,
}

impl Resolver<'_> {
    /// Gives the copy, and whether an array among its own values repeats it.
    fn resolve(&mut self, id: u32) -> Res<(u32, bool)> {
        let source = *self.template.element(id);
        let mut repeats = false;
        let attrs = self.tree.attrs.len();
        for attr in source.attrs.of(&self.template.attrs) {
            let from = self.tree.nodes.len();
            for &node in attr.value.of(&self.template.nodes) {
                let Some(node) = self.fill(node) else {
                    continue;
                };
                if let Node::Value(value) = node {
                    if value.ty == ty::BUILT {
                        return model("an element in an attribute");
                    }
                    repeats |= is_repeated(&value);
                }
                self.tree.nodes.push(node);
            }
            let value = Span::new(from, self.tree.nodes.len());
            if !value.is_empty() {
                self.tree.attrs.push(Attr {
                    name: attr.name,
                    value,
                });
            }
        }
        let attrs = Span::new(attrs, self.tree.attrs.len());

        let pending = self.tree.pending.len();
        for &node in source.kids.of(&self.template.nodes) {
            if let Node::Element(child) = node {
                if self.is_left_out(child) {
                    continue;
                }
                let (child, repeated) = self.resolve(child)?;
                if repeated {
                    self.repeat(child)?;
                } else {
                    self.tree.pending.push(Node::Element(child));
                }
                continue;
            }
            let Some(node) = self.fill(node) else {
                continue;
            };
            if let Node::Value(value) = node {
                if value.ty == ty::BUILT {
                    self.budget.spend(value.len as usize)?;
                    for at in value.off..value.off + value.len {
                        let root = self.tree.roots[at as usize];
                        self.tree.pending.push(Node::Element(root));
                    }
                    continue;
                }
                repeats |= is_repeated(&value);
            }
            self.tree.pending.push(node);
        }
        let element = Element {
            dependency: NONE,
            attrs,
            has_element: false,
            ..source
        };
        Ok((self.tree.close(element, pending as u32), repeats))
    }

    /// Whether the value that `child` depends on is NULL.
    fn is_left_out(&self, child: u32) -> bool {
        match self
            .args
            .get(self.template.element(child).dependency as usize)
        {
            Some(value) => value.ty == ty::NULL,
            None => false,
        }
    }

    /// The node with the value for its hole, or `None` where that puts nothing there.
    fn fill(&self, node: Node) -> Option<Node> {
        let Node::Hole { id, optional } = node else {
            return Some(node);
        };
        let value = *self.args.get(id as usize)?;
        if optional && value.ty != ty::BUILT && value.is_empty(self.data) {
            return None;
        }
        Some(Node::Value(value))
    }

    /// Adds to the pending nodes one copy of the element for each item of its first array,
    /// and so on for the arrays after it.
    fn repeat(&mut self, id: u32) -> Res<()> {
        let element = *self.tree.element(id);
        let Some((at, array)) = self.first_array(&element) else {
            self.tree.pending.push(Node::Element(id));
            return Ok(());
        };
        let items = array.items(self.data);
        let nodes = self.tree.count(&element);
        self.budget.spend(items.len().saturating_mul(nodes))?;
        self.tree.shared |= items.len() > 1 && element.has_element;
        for item in items {
            let copy = self.copy_with(&element, at, item);
            self.repeat(copy)?;
        }
        Ok(())
    }

    /// The first array that has items, of the element's children and then of its attributes,
    /// and which of the tree's nodes it is.
    fn first_array(&self, element: &Element) -> Option<(usize, Value)> {
        let find = |span: Span| {
            for at in span.start as usize..span.end as usize {
                if let Node::Value(value) = self.tree.nodes[at]
                    && is_repeated(&value)
                {
                    return Some((at, value));
                }
            }
            None
        };
        if let Some(found) = find(element.kids) {
            return Some(found);
        }
        for attr in self.tree.attrs(element) {
            if let Some(found) = find(attr.value) {
                return Some(found);
            }
        }
        None
    }

    /// A copy of `element` with `item` for the node at `replaced`. An empty string is no node.
    fn copy_with(&mut self, element: &Element, replaced: usize, item: Value) -> u32 {
        let attrs = self.tree.attrs.len();
        for at in element.attrs.start as usize..element.attrs.end as usize {
            let attr = self.tree.attrs[at];
            let value = self.copy_nodes(attr.value, replaced, item);
            if !value.is_empty() {
                self.tree.attrs.push(Attr { value, ..attr });
            }
        }
        let attrs = Span::new(attrs, self.tree.attrs.len());
        let kids = self.copy_nodes(element.kids, replaced, item);
        self.tree.add(Element {
            attrs,
            kids,
            ..*element
        })
    }

    fn copy_nodes(&mut self, span: Span, replaced: usize, item: Value) -> Span {
        let from = self.tree.nodes.len();
        for at in span.start as usize..span.end as usize {
            let node = self.tree.nodes[at];
            if at != replaced {
                self.tree.nodes.push(node);
            } else if item.len != 0 || !item.is_string() {
                self.tree.nodes.push(Node::Value(item));
            }
        }
        Span::new(from, self.tree.nodes.len())
    }
}

/// Whether the value is an array with items, which its element is repeated for.
fn is_repeated(value: &Value) -> bool {
    value.is_array() && !value.is_empty_array()
}

impl Template {
    /// Whether a program can write what the template's tree is written as.
    pub fn is_compilable(&self) -> bool {
        !self.has_literal_array
    }

    fn new(offset: u32, tree: Tree, names: Vec<(u32, NameId)>) -> Res<Template> {
        let mut template = Template {
            offset,
            tree,
            names,
            nodes: 0,
            reuses_value: false,
            has_literal_array: false,
        };
        let tree = &template.tree;
        // A bit for each value.
        let mut used = [0u64; MAX_SUBSTITUTIONS / 64];
        for node in &tree.nodes {
            match node {
                Node::Hole { id, .. } => {
                    let bit = 1 << (*id % 64);
                    match used.get_mut(*id as usize / 64) {
                        Some(used) if *used & bit == 0 => *used |= bit,
                        _ => template.reuses_value = true,
                    }
                }
                Node::Value(value) => template.has_literal_array |= is_repeated(value),
                _ => {}
            }
        }
        if !tree.spliced {
            for element in &tree.elements {
                template.nodes += tree.count(element);
            }
            return Ok(template);
        }
        // An element that is there twice counts twice. Each one is after those in it.
        let mut sizes: Vec<(usize, usize)> = Vec::with_capacity(tree.elements.len());
        for element in &tree.elements {
            let mut nodes = tree.count(element);
            let mut depth = 0;
            for kid in tree.kids(element) {
                if let Node::Element(id) = kid {
                    let (inner_nodes, inner_depth) = sizes[*id as usize];
                    nodes = nodes.saturating_add(inner_nodes);
                    depth = depth.max(inner_depth + 1);
                }
            }
            sizes.push((nodes, depth));
        }
        let (nodes, depth) = sizes[tree.root as usize];
        if depth > MAX_DEPTH {
            return model("elements nested too deeply");
        }
        template.nodes = nodes;
        Ok(template)
    }
}
