//! Only the variable payloads are packed. Links and revision stay aligned, and reads of
//! packed fields always copy the value rather than borrowing an unaligned field.
use super::{Digest, IdIndex, Name, Node, Text, Value};
use crate::codec::{
    Error, Result,
    json::{Link, Range},
};

#[derive(Clone, Copy)]
#[repr(C, packed)]
struct Packed<T>(T);

#[derive(Clone, Copy)]
#[repr(C, packed)]
struct StoredText {
    range: Range,
    source: u32,
}

impl StoredText {
    fn new(text: Text) -> Result<Self> {
        Ok(Self {
            range: Range::new(text.span)?,
            source: u32::try_from(text.source).map_err(|_| Error::Limit)?,
        })
    }

    #[inline]
    fn view(self) -> Text {
        Text {
            source: self.source as usize,
            span: self.range.span(),
        }
    }

    fn shift(&mut self, base: u32) -> Result<()> {
        self.source = self.source.checked_add(base).ok_or(Error::Limit)?;
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
enum StoredName {
    #[default]
    None,
    Mapped(StoredText, Packed<Digest>),
    Pointer(StoredText, Packed<Digest>),
    Static(Packed<&'static str>),
}

#[derive(Clone, Copy, Default)]
enum StoredValue {
    Object,
    Array,
    Fragments,
    Base64Fragments,
    Utf8Media,
    String(StoredText),
    // The scanner leaves the end at zero until the closing quote arrives.
    OpenString(StoredText),
    Number(StoredText),
    Bool(bool),
    #[default]
    Null,
    Text(Packed<&'static str>),
    Unsigned(Packed<u64>),
    Id(Packed<u32>),
}

/// A native member keeps either its scanner key or its position in an append-only array.
#[derive(Clone, Copy, Default)]
pub(super) enum Input {
    #[default]
    None,
    Key(Range),
    Element(Element),
}

#[derive(Clone, Copy)]
#[repr(C, packed)]
pub(super) struct Element {
    pub first: u32,
    pub index: u32,
}

#[derive(Default)]
pub(super) struct Slot {
    name: StoredName,
    value: StoredValue,
    pub first: Link,
    pub next: Link,
    pub parent: Link,
    pub last: Link,
    pub revision: u64,
    pub origin: Link,
    pub carrier: Option<&'static str>,
    pub origin_next: Link,
    pub origins: Link,
    pub last_origin: Link,
    pub published: bool,
    pub published_through: Link,
    pub input: Input,
}

impl Slot {
    pub fn new(name: Option<Name>, value: Value) -> Result<Self> {
        let mut slot = Self::default();
        if let Some(name) = name {
            slot.set_name(name)?;
            if let StoredName::Mapped(text, _) = slot.name
                && text.source == 0
            {
                slot.input = Input::Key(text.range);
            }
        }
        slot.set_value(value)?;
        Ok(slot)
    }

    pub fn set_name(&mut self, name: Name) -> Result<()> {
        self.name = match name {
            Name::Mapped(text, digest) => StoredName::Mapped(StoredText::new(text)?, Packed(digest)),
            Name::Pointer(text, digest) => StoredName::Pointer(StoredText::new(text)?, Packed(digest)),
            Name::Static(s) => StoredName::Static(Packed(s)),
        };
        Ok(())
    }

    #[inline]
    pub fn name(&self) -> Option<Name> {
        Some(match self.name {
            StoredName::None => return None,
            StoredName::Mapped(t, d) => Name::Mapped(t.view(), d.0),
            StoredName::Pointer(t, d) => Name::Pointer(t.view(), d.0),
            StoredName::Static(s) => Name::Static(s.0),
        })
    }

    pub fn set_value(&mut self, value: Value) -> Result<()> {
        use StoredValue as V;
        self.value = match value {
            Value::Object => V::Object,
            Value::Array => V::Array,
            Value::Fragments => V::Fragments,
            Value::Base64Fragments => V::Base64Fragments,
            Value::Utf8Media => V::Utf8Media,
            Value::String(mut t) if t.span.end == 0 => {
                t.span.end = t.span.start;
                V::OpenString(StoredText::new(t)?)
            }
            Value::String(t) => V::String(StoredText::new(t)?),
            Value::Number(t) => V::Number(StoredText::new(t)?),
            Value::Bool(b) => V::Bool(b),
            Value::Null => V::Null,
            Value::Text(s) => V::Text(Packed(s)),
            Value::Unsigned(n) => V::Unsigned(Packed(n)),
            Value::Id(IdIndex(id)) => V::Id(Packed(id)),
        };
        Ok(())
    }

    #[inline]
    pub fn value(&self) -> Value {
        use StoredValue as V;
        match self.value {
            V::Object => Value::Object,
            V::Array => Value::Array,
            V::Fragments => Value::Fragments,
            V::Base64Fragments => Value::Base64Fragments,
            V::Utf8Media => Value::Utf8Media,
            V::String(t) => Value::String(t.view()),
            V::OpenString(t) => {
                let mut text = t.view();
                text.span.end = 0;
                Value::String(text)
            }
            V::Number(t) => Value::Number(t.view()),
            V::Bool(b) => Value::Bool(b),
            V::Null => Value::Null,
            V::Text(s) => Value::Text(s.0),
            V::Unsigned(n) => Value::Unsigned(n.0),
            V::Id(id) => Value::Id(IdIndex(id.0)),
        }
    }

    #[inline]
    pub fn view(&self) -> Node {
        Node {
            name: self.name(),
            value: self.value(),
            first: self.first.get(),
            next: self.next.get(),
            last: self.last.get(),
            parent: self.parent.get(),
            revision: self.revision,
        }
    }

    pub fn shift(&mut self, base: u32, sources: u32, ids: u32) -> Result<()> {
        if let StoredName::Mapped(text, _) | StoredName::Pointer(text, _) = &mut self.name {
            text.shift(sources)?;
        }
        match &mut self.value {
            StoredValue::String(t) | StoredValue::OpenString(t) | StoredValue::Number(t) => t.shift(sources)?,
            StoredValue::Id(id) => id.0 = id.0.checked_add(ids).ok_or(Error::Limit)?,
            _ => {}
        }
        if let Input::Element(element) = &mut self.input {
            element.first = element.first.checked_add(base).ok_or(Error::Limit)?;
        }
        self.first.shift(base)?;
        self.next.shift(base)?;
        self.last.shift(base)?;
        self.parent.shift(base)?;
        self.origin.shift(base)?;
        self.origin_next.shift(base)?;
        self.origins.shift(base)?;
        self.last_origin.shift(base)?;
        self.published_through.shift(base)
    }

    /// Parents precede children in both parsers, so they can share append's linking step
    /// without marking imported nodes as edited.
    pub fn attach(nodes: &mut [Self], parent: usize, child: usize) -> Result<()> {
        let link = Link::new(child)?;
        let last = nodes[parent].last.get();
        if matches!(nodes[parent].value, StoredValue::Array) && !matches!(nodes[child].input, Input::Key(_)) {
            nodes[child].input = match last.map(|i| nodes[i].input) {
                None => Input::Element(Element {
                    first: child as u32,
                    index: 0,
                }),
                Some(Input::Element(prev)) => Input::Element(Element {
                    first: prev.first,
                    index: prev.index.checked_add(1).ok_or(Error::Limit)?,
                }),
                _ => Input::None,
            };
        }
        if let Some(last) = last {
            nodes[last].next = link;
        } else {
            nodes[parent].first = link;
        }
        nodes[parent].last = link;
        nodes[child].parent = Link::new(parent)?;
        Ok(())
    }
}
