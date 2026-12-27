//! Document strings indexed by what they spell, so that matching a client's tool names or call
//! IDs costs one search each rather than a scan of every declaration or call.
use crate::codec::{
    Error, Result,
    document::{Document, Name},
    encode,
    table::Table,
};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

/// Hash of the string, group, place in push order, string node and the caller's value.
pub(crate) type Entry = (u64, usize, usize, usize, usize);

/// A sorted index in a table charged to the document's metadata quota; see
/// [`Document::with_table`].
pub(crate) struct Strings<'t> {
    entries: &'t mut Table<Entry>,
    hasher: RandomState,
}

impl<'t> Strings<'t> {
    pub(crate) fn new(entries: &'t mut Table<Entry>) -> Self {
        Self {
            entries,
            hasher: RandomState::new(),
        }
    }

    /// Adds the string at node `key` to `group` with `value`. A node that holds no string
    /// matches nothing.
    pub(crate) fn push(&mut self, doc: &Document, key: usize, group: usize, value: usize) -> Result<()> {
        if let Some(hash) = self.hash(doc, key)? {
            let place = self.entries.len();
            self.entries.push((hash, group, place, key, value))?;
        }
        Ok(())
    }

    /// How many strings were pushed: as `below`, [`Self::find`] sees only those.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Orders the entries for [`Self::find`]; call it once, after the last push.
    pub(crate) fn sort(&mut self) {
        self.entries.sort_unstable();
    }

    /// The place and value of each entry of `group` placed before `below` that spells what node
    /// `key` does, in push order.
    pub(crate) fn find<'a>(
        &'a self,
        doc: &'a Document,
        key: usize,
        group: usize,
        below: usize,
    ) -> Result<impl DoubleEndedIterator<Item = Result<(usize, usize)>> + 'a> {
        let hash = self.hash(doc, key)?.ok_or(Error::Schema)?;
        let start = self.entries.partition_point(|e| (e.0, e.1) < (hash, group));
        let end = start + self.entries[start..].partition_point(|e| (e.0, e.1, e.2) < (hash, group, below));
        Ok(self.entries[start..end]
            .iter()
            .filter_map(move |&(_, _, place, node, value)| match doc.equal_strings(node, key) {
                Ok(true) => Some(Ok((place, value))),
                Ok(false) => None,
                Err(error) => Some(Err(error)),
            }))
    }

    fn hash(&self, doc: &Document, node: usize) -> Result<Option<u64>> {
        let mut chars = match doc.chars(node) {
            Ok(chars) => chars,
            Err(Error::Schema) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut state = self.hasher.build_hasher();
        while let Some(c) = chars.next_scalar()? {
            state.write_u32(c.into());
        }
        Ok(Some(state.finish()))
    }
}

/// The most bytes of function names the results of one request may repeat. Providers take names
/// of some 64 bytes, so no real request comes near; without a limit, one name of megabytes under
/// thousands of small results becomes gigabytes.
const MAX_REPEATED_NAMES: usize = 32 << 20;

/// The bytes a destination that names the function in every tool result writes for the names
/// that the client gave only in its calls.
#[derive(Default)]
pub(crate) struct RepeatedNames(usize);

impl RepeatedNames {
    /// Counts one more result of a call of `function`. The refusal comes from the fence, where
    /// `Unsupported` answers the client with 400.
    pub(crate) fn add(&mut self, doc: &Document, function: usize) -> Result<()> {
        self.0 += encode::measure(|e| {
            for key in ["name", "namespace"] {
                if let Some(name) = doc.member(function, key)? {
                    doc.write(name, e)?;
                }
            }
            Ok(())
        })?;
        if self.0 > MAX_REPEATED_NAMES {
            return Err(Error::Unsupported);
        }
        Ok(())
    }
}

/// A decoded member name, as the key of a lookup by name. `Document::member` scans, so matching
/// every member of one object against another needs a map.
pub(crate) fn name_text(doc: &Document, name: Name) -> Result<String> {
    let mut chars = doc.name_chars(name)?;
    let mut text = String::new();
    while let Some(c) = chars.next_scalar()? {
        text.push(c);
    }
    Ok(text)
}
