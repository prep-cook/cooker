use super::{Digest, Error, Frame, Key, Kind, Node, Result, Scanner, Source, Span};
use crate::codec::table::charge;

/// One-based so an empty link is zero, including in a new slot.
#[derive(Clone, Copy, Default)]
pub(in crate::codec) struct Link(u32);

impl Link {
    #[inline]
    pub(in crate::codec) fn new(index: usize) -> Result<Self> {
        let index = u32::try_from(index).map_err(|_| Error::Limit)?;
        Ok(Self(index.checked_add(1).ok_or(Error::Limit)?))
    }

    #[inline]
    pub(in crate::codec) fn get(self) -> Option<usize> {
        (self.0 as usize).checked_sub(1)
    }

    pub(in crate::codec) fn shift(&mut self, base: u32) -> Result<()> {
        if self.0 != 0 {
            self.0 = self.0.checked_add(base).ok_or(Error::Limit)?;
        }
        Ok(())
    }
}

/// A source can outlive its first segments, so offsets must stay wide even for short texts.
#[derive(Clone, Copy, Default)]
#[repr(C, packed)]
pub(in crate::codec) struct Range {
    start: u64,
    len: u32,
}

impl Range {
    #[inline]
    pub(in crate::codec) fn new(span: Span) -> Result<Self> {
        let len = span.end.checked_sub(span.start).ok_or(Error::Position)?;
        Ok(Self {
            start: span.start,
            len: u32::try_from(len).map_err(|_| Error::Limit)?,
        })
    }

    #[inline]
    pub(in crate::codec) fn span(self) -> Span {
        Span {
            start: self.start,
            end: self.start + u64::from(self.len),
        }
    }
}

/// Scanned coordinates. Even an empty member name includes its quotes, so zero length
/// distinguishes an absent key without an extra tag.
pub struct Slot {
    pub kind: Kind,
    pub span: Span,
    pub validated_end: u64,
    pub(super) key: Range,
    pub(super) key_digest: Digest,
    pub(super) first: Link,
    pub(super) next: Link,
    pub(super) parent: Link,
}

impl Slot {
    #[inline]
    pub(super) fn key(&self) -> Option<Span> {
        (self.key.len != 0).then(|| self.key.span())
    }

    #[inline]
    pub(in crate::codec) fn view(&self) -> Node {
        Node {
            kind: self.kind,
            span: self.span,
            validated_end: self.validated_end,
            key: self.key(),
            key_digest: self.key_digest,
            first: self.first.get(),
            next: self.next.get(),
            parent: self.parent.get(),
        }
    }
}

/// A batch larger than the next growth step needs no extra slack.
pub(in crate::codec) fn capacity(needed: usize, current: usize) -> Result<usize> {
    if needed <= current {
        return Ok(current);
    }
    let next = current.checked_add(current / 2).ok_or(Error::Limit)?;
    Ok(next.max(8).max(needed))
}

impl Scanner {
    /// The document needs the scanned nodes, but not the duplicate-key index.
    pub(in crate::codec) fn prepare_import(&mut self, source: &Source) -> Result<()> {
        self.validate_source(source)?;
        self.frames = Vec::new();
        self.keys = Vec::new();
        self.open = Vec::new();
        self.key_heads = Default::default();
        self.charge_capacity()
    }

    pub(super) fn reserve(&mut self, nodes: usize, frames: usize, keys: usize) -> Result<()> {
        let n = capacity(self.nodes.len() + nodes, self.nodes.capacity())?;
        let f = capacity(self.frames.len() + frames, self.frames.capacity())?;
        let k = capacity(self.keys.len() + keys, self.keys.capacity())?;
        if (n, f, k) == (self.nodes.capacity(), self.frames.capacity(), self.keys.capacity()) {
            return Ok(());
        }
        charge(&mut self.metadata, bytes(n, f, k)?)?;
        let result = self.grow(n, f, k);
        self.charge_capacity()?;
        result
    }

    fn charge_capacity(&mut self) -> Result<()> {
        let held = bytes(self.nodes.capacity(), self.frames.capacity(), self.keys.capacity())?;
        charge(&mut self.metadata, held)
    }

    fn grow(&mut self, n: usize, f: usize, k: usize) -> Result<()> {
        if n > self.nodes.capacity() {
            self.nodes
                .try_reserve_exact(n - self.nodes.len())
                .map_err(|_| Error::Limit)?;
        }
        if f > self.frames.capacity() {
            self.frames
                .try_reserve_exact(f - self.frames.len())
                .map_err(|_| Error::Limit)?;
        }
        if k > self.keys.capacity() {
            self.keys
                .try_reserve_exact(k - self.keys.len())
                .map_err(|_| Error::Limit)?;
            self.key_heads
                .try_reserve(k - self.key_heads.len())
                .map_err(|_| Error::Limit)?;
            self.open
                .try_reserve_exact(k - self.open.len())
                .map_err(|_| Error::Limit)?;
        }
        Ok(())
    }
}

fn bytes(nodes: usize, frames: usize, keys: usize) -> Result<usize> {
    // Four buckets per key cover spare hash slots, control bytes and the open-key stack.
    nodes
        .checked_mul(size_of::<Slot>())
        .and_then(|v| v.checked_add(frames.checked_mul(size_of::<Frame>())?))
        .and_then(|v| v.checked_add(keys.checked_mul(size_of::<Key>() + 4 * 32)?))
        .ok_or(Error::Limit)
}
