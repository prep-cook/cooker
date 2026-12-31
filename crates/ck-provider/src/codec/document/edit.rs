//! Document mutations: node edits, adopted sources and provenance bindings.

use super::{Document, Input, Name, Node, Text, Value};
use crate::codec::{
    Error, Result,
    event::FieldSpans,
    source::{Source, Span},
};
use ck_stream::{Lease, Writer};

/// Where an adopted record's texts now live.
#[derive(Clone, Copy)]
pub struct Adopted {
    source: usize,
    offset: u64,
}

impl Adopted {
    /// Maps a text of the adopted record, which has a single source.
    pub(crate) fn text(self, text: Text) -> Result<Text> {
        if text.source != 0 {
            return Err(Error::Position);
        }
        Ok(Text {
            source: self.source,
            span: Span {
                start: self.offset + text.span.start,
                end: self.offset + text.span.end,
            },
        })
    }
}

impl Document {
    /// Binds `node` to the pointer and scalar value that its just-committed `request.field`
    /// record holds at `field`. Strings and numbers keep their JSON type; containers, booleans,
    /// nulls and media references keep their value.
    pub fn bind_field(&mut self, owner: &mut Writer, node: usize, lease: Lease, field: FieldSpans) -> Result<()> {
        let record = lease.record();
        if field.pointer.end > record.len() || field.value.is_some_and(|value| value.end > record.len()) {
            return Err(Error::Position);
        }
        let scalar = match (field.value, self.node(node)?.value) {
            (None, _) | (Some(_), Value::Bool(_) | Value::Null) => None,
            (Some(span), Value::Number(_) | Value::Unsigned(_)) => Some((span, Value::Number as fn(Text) -> Value)),
            (
                Some(span),
                Value::String(_)
                | Value::Text(_)
                | Value::Id(_)
                | Value::Fragments
                | Value::Base64Fragments
                | Value::Utf8Media,
            ) => Some((span, Value::String as fn(Text) -> Value)),
            (Some(_), Value::Object | Value::Array) => return Err(Error::Schema),
        };
        let record = self.adopt_lease(owner, lease)?;
        if self.nodes[node].name.is_some() {
            let text = |span| record.text(Text { source: 0, span });
            self.nodes[node].name = Some(match field.name {
                Some((span, digest)) => Name::Pointer(text(span)?, digest),
                None => self.pointer_name(text(field.pointer)?)?,
            });
        }
        if let Some((span, value)) = scalar {
            self.nodes[node].value = value(record.text(Text { source: 0, span })?);
        }
        Ok(())
    }

    /// The text that a just-committed record holds at `span`, counted from the record's start.
    pub(crate) fn bind_text(&mut self, owner: &mut Writer, lease: Lease, span: Span) -> Result<Text> {
        if span.end > lease.record().len() {
            return Err(Error::Position);
        }
        self.adopt_lease(owner, lease)?.text(Text { source: 0, span })
    }

    /// Moves a whole committed record into the records source.
    fn adopt_lease(&mut self, owner: &mut Writer, lease: Lease) -> Result<Adopted> {
        let record = lease.record();
        let source = self.records_source(owner)?;
        let offset = self.sources[source].push(lease, record.start..record.end)?.start;
        Ok(Adopted { source, offset })
    }

    /// The source that holds adopted records, created on first use.
    fn records_source(&mut self, owner: &mut Writer) -> Result<usize> {
        if let Some(records) = self.records {
            return Ok(records);
        }
        self.reserve(0, 1, 0)?;
        let source = Source::new(owner)?;
        if source.stream_id() != self.stream_id() {
            return Err(Error::Position);
        }
        self.records = Some(self.sources.len());
        self.sources.push(source);
        Ok(self.sources.len() - 1)
    }

    pub fn retain_text(&mut self, mut event: Document, text: Text) -> Result<Text> {
        self.adopt_record(&mut event)?.text(text)
    }

    /// Moves a decoded record's lease into this document's records source. The record's nodes
    /// stay behind; [`Adopted::text`] maps their texts.
    pub fn adopt_record(&mut self, event: &mut Document) -> Result<Adopted> {
        if self.stream_id() != event.stream_id() || event.sources.len() != 1 {
            return Err(Error::Position);
        }
        let source = event.sources.pop().ok_or(Error::Position)?;
        if let Some(records) = self.records {
            let offset = self.sources[records].append(source)?;
            return Ok(Adopted {
                source: records,
                offset,
            });
        }
        self.reserve(0, 1, 0)?;
        self.records = Some(self.sources.len());
        self.sources.push(source);
        Ok(Adopted {
            source: self.sources.len() - 1,
            offset: 0,
        })
    }

    /// Copies the subtree at `node` of an adopted record under `name`, mapping its texts. A
    /// record is decoded JSON, so it holds no [`Value::Id`] whose index would need mapping.
    pub fn copy_adopted(
        &mut self,
        event: &Document,
        node: usize,
        adopted: Adopted,
        name: Option<Name>,
    ) -> Result<usize> {
        let source = event.node(node)?;
        let value = match source.value {
            Value::String(text) => Value::String(adopted.text(text)?),
            Value::Number(text) => Value::Number(adopted.text(text)?),
            value => value,
        };
        let target = self.add(name, value)?;
        let mut child = source.first;
        while let Some(index) = child {
            let node = event.node(index)?;
            child = node.next;
            let name = match node.name {
                Some(Name::Mapped(text, digest)) => Some(Name::Mapped(adopted.text(text)?, digest)),
                Some(Name::Pointer(text, digest)) => Some(Name::Pointer(adopted.text(text)?, digest)),
                name => name,
            };
            let copy = self.copy_adopted(event, index, adopted, name)?;
            self.append(target, copy)?;
        }
        Ok(target)
    }

    pub fn retire_scratch(&mut self) -> Result<()> {
        for source in &mut self.sources {
            source.retire_scratch()?;
        }
        Ok(())
    }

    /// Bind trusted provenance to a stable node, independently of its array position.
    /// JSON imports never create these associations; absorb remaps their node indexes.
    pub fn bind_origin(&mut self, entry: usize, parent: usize, carrier: Option<&'static str>) -> Result<()> {
        self.node(parent)?;
        let old = self.node(entry)?.origin;
        if old == Some((parent, carrier)) {
            return Ok(());
        }
        self.unlink_origin(entry);
        self.nodes[entry].origin = Some((parent, carrier));
        self.nodes[entry].origin_next = None;
        if let Some(last) = self.nodes[parent].last_origin {
            self.nodes[last].origin_next = Some(entry);
        } else {
            self.nodes[parent].origins = Some(entry);
        }
        self.nodes[parent].last_origin = Some(entry);
        Ok(())
    }

    /// Ends `entry`'s binding, so its former node no longer lists it among its origins. An
    /// entry removed from its list must be unbound: egress reads a node's origins, not the list.
    pub fn unbind_origin(&mut self, entry: usize) -> Result<()> {
        self.check_live()?;
        self.node(entry)?;
        self.unlink_origin(entry);
        self.nodes[entry].origin = None;
        self.nodes[entry].origin_next = None;
        Ok(())
    }

    /// Removes `entry` from the origins list of the node it is bound to, if any.
    fn unlink_origin(&mut self, entry: usize) {
        let Some((parent, _)) = self.nodes[entry].origin else {
            return;
        };
        let mut at = self.nodes[parent].origins;
        let mut previous: Option<usize> = None;
        while let Some(index) = at {
            let next = self.nodes[index].origin_next;
            if index == entry {
                if let Some(previous) = previous {
                    self.nodes[previous].origin_next = next;
                } else {
                    self.nodes[parent].origins = next;
                }
                if self.nodes[parent].last_origin == Some(entry) {
                    self.nodes[parent].last_origin = previous;
                }
                return;
            }
            previous = Some(index);
            at = next;
        }
    }

    pub fn clone_tree(&mut self, node: usize) -> Result<usize> {
        let source = self.node(node)?;
        let target = self.add(source.name, source.value)?;
        let mut child = source.first;
        while let Some(index) = child {
            child = self.node(index)?.next;
            let copy = self.clone_tree(index)?;
            self.append(target, copy)?;
        }
        Ok(target)
    }

    pub fn add(&mut self, name: Option<Name>, value: Value) -> Result<usize> {
        self.reserve(1, 0, 0)?;
        let index = self.nodes.len();
        self.nodes.push(Node {
            name,
            value,
            first: None,
            next: None,
            last: None,
            parent: None,
            revision: 0,
            origin: None,
            origin_next: None,
            origins: None,
            last_origin: None,
            published: false,
            published_through: 0,
            input: match name {
                Some(Name::Mapped(Text { source: 0, span }, _)) => Some(Input::Key(span)),
                _ => None,
            },
        });
        Ok(index)
    }
    pub fn append(&mut self, parent: usize, child: usize) -> Result<()> {
        if !matches!(
            self.node(parent)?.value,
            Value::Object | Value::Array | Value::Fragments | Value::Base64Fragments | Value::Utf8Media
        ) || self.node(child)?.next.is_some()
            || self.node(child)?.parent.is_some()
        {
            return Err(Error::Schema);
        }
        Node::number_element(&mut self.nodes, parent, child);
        if let Some(last) = self.nodes[parent].last {
            self.nodes[last].next = Some(child);
        } else {
            self.nodes[parent].first = Some(child);
        }
        self.nodes[parent].last = Some(child);
        self.nodes[child].parent = Some(parent);
        self.nodes[child].revision = self.nodes[child].revision.checked_add(1).ok_or(Error::Limit)?;
        Ok(())
    }
    /// Makes string `node` a list of fragments that more text can follow, keeping its text.
    pub fn fragments(&mut self, node: usize) -> Result<()> {
        let value = self.node(node)?.value;
        if !matches!(value, Value::Fragments) {
            let first = self.add(None, value)?;
            self.replace(node, Value::Fragments)?;
            self.append(node, first)?;
        }
        Ok(())
    }
    /// Native arrays and provenance lists grow by appending during Chat ingress. An
    /// edited array no longer has native positions and must use its current order.
    pub(crate) fn element_index(&self, parent: usize, child: usize) -> Result<usize> {
        if let Some(Input::Element { first, index }) = self.node(child)?.input
            && self.node(parent)?.first == Some(first)
            && matches!(self.node(first)?.input, Some(Input::Element { index: 0, .. }))
        {
            return Ok(index);
        }
        self.children(parent)?.position(|n| n == child).ok_or(Error::Schema)
    }

    pub fn detach(&mut self, parent: usize, child: usize) -> Result<()> {
        self.check_live()?;
        let mut at = self.node(parent)?.first;
        let mut previous: Option<usize> = None;
        while let Some(i) = at {
            #[cfg(any(test, feature = "testing"))]
            super::CHILD_STEPS.set(super::CHILD_STEPS.get() + 1);
            if i == child {
                self.unlink(parent, previous, i)?;
                return Ok(());
            }
            previous = Some(i);
            at = self.nodes[i].next;
        }
        Err(Error::Position)
    }
    /// Filter in place. The predicate can edit each subtree, but not the sibling list itself.
    pub fn retain_children(
        &mut self,
        parent: usize,
        mut keep: impl FnMut(&mut Self, usize) -> Result<bool>,
    ) -> Result<()> {
        let mut next = self.node(parent)?.first;
        let mut previous = None;
        while let Some(child) = next {
            next = self.node(child)?.next;
            if keep(self, child)? {
                previous = Some(child);
            } else {
                self.unlink(parent, previous, child)?;
            }
        }
        Ok(())
    }

    fn unlink(&mut self, parent: usize, previous: Option<usize>, i: usize) -> Result<()> {
        let next = self.nodes[i].next;
        // A gap invalidates the positions for the whole list. Removing its head changes
        // the first child, so the remaining positions already fail the identity check.
        if previous.is_some() && next.is_some() && matches!(self.nodes[parent].value, Value::Array) {
            let first = self.nodes[parent].first.ok_or(Error::Schema)?;
            if matches!(self.nodes[first].input, Some(Input::Element { .. })) {
                self.nodes[first].input = None;
            }
        }
        if let Some(p) = previous {
            self.nodes[p].next = next;
        } else {
            self.nodes[parent].first = next;
        }
        self.nodes[i].next = None;
        if self.nodes[parent].last == Some(i) {
            self.nodes[parent].last = previous;
        }
        self.nodes[i].parent = None;
        self.nodes[i].revision = self.nodes[i].revision.checked_add(1).ok_or(Error::Limit)?;
        if self.nodes[parent].published_through as usize == i + 1 {
            self.nodes[parent].published_through = previous.map_or(0, |p| u32::try_from(p + 1).unwrap_or(0));
        }
        Ok(())
    }
    pub fn remove(&mut self, parent: usize, name: &str) -> Result<Option<usize>> {
        let child = self.member(parent, name)?;
        if let Some(child) = child {
            self.detach(parent, child)?;
        }
        Ok(child)
    }
    pub fn rename(&mut self, index: usize, name: &'static str) -> Result<()> {
        self.check_live()?;
        let node = self.nodes.get_mut(index).ok_or(Error::Position)?;
        node.name = Some(Name::Static(name));
        node.revision = node.revision.checked_add(1).ok_or(Error::Limit)?;
        Ok(())
    }
    pub fn replace(&mut self, index: usize, value: Value) -> Result<()> {
        self.check_live()?;
        let n = self.nodes.get_mut(index).ok_or(Error::Position)?;
        n.value = value;
        n.first = None;
        n.last = None;
        n.revision = n.revision.checked_add(1).ok_or(Error::Limit)?;
        Ok(())
    }
    pub fn set(&mut self, parent: usize, name: &'static str, value: Value) -> Result<usize> {
        if let Some(i) = self.member(parent, name)? {
            self.replace(i, value)?;
            Ok(i)
        } else {
            let i = self.add(Some(Name::Static(name)), value)?;
            self.append(parent, i)?;
            Ok(i)
        }
    }
    /// Lays `incoming` over `target`: two objects merge member by member, so a member the update
    /// leaves out stays; anything else replaces what was there. `incoming` is used up.
    pub fn merge(&mut self, target: usize, incoming: usize) -> Result<()> {
        if !matches!(self.node(target)?.value, Value::Object) || !matches!(self.node(incoming)?.value, Value::Object) {
            return self.transplant(target, incoming);
        }
        while let Some(child) = self.node(incoming)?.first {
            self.detach(incoming, child)?;
            let name = self.node(child)?.name.ok_or(Error::Schema)?;
            let mut existing = None;
            for current in self.children(target)? {
                if self.names_equal(name, self.node(current)?.name.ok_or(Error::Schema)?)? {
                    existing = Some(current);
                    break;
                }
            }
            if let Some(existing) = existing {
                self.merge(existing, child)?;
            } else {
                self.append(target, child)?;
            }
        }
        Ok(())
    }

    pub fn transplant(&mut self, target: usize, from: usize) -> Result<()> {
        let value = self.node(from)?;
        let node = self.nodes.get_mut(target).ok_or(Error::Position)?;
        node.value = value.value;
        node.first = value.first;
        node.last = value.last;
        node.revision = node.revision.checked_add(1).ok_or(Error::Limit)?;
        let mut child = value.first;
        while let Some(i) = child {
            self.nodes[i].parent = Some(target);
            self.nodes[i].revision = self.nodes[i].revision.checked_add(1).ok_or(Error::Limit)?;
            child = self.nodes[i].next;
        }
        Ok(())
    }
}

impl Node {
    pub(super) fn number_element(nodes: &mut [Node], parent: usize, child: usize) {
        if matches!(nodes[parent].value, Value::Array) && !matches!(nodes[child].input, Some(Input::Key(_))) {
            nodes[child].input = match nodes[parent].last {
                None => Some(Input::Element { first: child, index: 0 }),
                Some(last) => match nodes[last].input {
                    Some(Input::Element { first, index }) => Some(Input::Element {
                        first,
                        index: index + 1,
                    }),
                    _ => None,
                },
            };
        }
    }

    pub(super) fn input_floor(self) -> u64 {
        let mut floor = u64::MAX;
        if let Some(Name::Mapped(Text { source: 0, span }, _)) = self.name {
            floor = span.start;
        }
        if let Value::String(Text { source: 0, span }) | Value::Number(Text { source: 0, span }) = self.value {
            floor = floor.min(span.start);
        }
        floor
    }
}

impl Document {
    pub(super) fn rebind_key(&mut self, scanner: &mut super::json::Scanner, index: usize) -> Result<()> {
        let node = self.nodes[index];
        if let (Some(Input::Key(span)), Some(name)) = (node.input, node.name) {
            if !scanner.needs_key(span) {
                self.nodes[index].input = None;
            } else if !matches!(name, Name::Mapped(Text { source: 0, .. }, _))
                && super::name::chars_equal(self.text_chars(Text { source: 0, span })?, self.name_chars(name)?)?
            {
                scanner.bind_key(span, name);
                self.nodes[index].input = None;
            }
        }
        Ok(())
    }

    /// For ingress that adds nodes in input order and only replaces raw spans with published
    /// ones. Stop at the first unpublished span. Later keys still have their input, and the
    /// scanner keeps any earlier unbound key alive independently.
    pub fn advance_input_floor(&mut self, scanner: &mut super::json::Scanner, next: &mut usize) -> Result<u64> {
        while *next < self.nodes.len() {
            self.rebind_key(scanner, *next)?;
            let floor = self.nodes[*next].input_floor();
            if floor != u64::MAX {
                let mut ancestor = *next;
                while let Some(parent) = self.nodes[ancestor].parent {
                    ancestor = parent;
                }
                if ancestor == self.root {
                    return Ok(floor);
                }
            }
            *next += 1;
        }
        Ok(u64::MAX)
    }
}
