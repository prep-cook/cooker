//! A prefix tree of turn fingerprints. Bindings can sit on internal nodes as well as leaves.

use std::ops::{Index, IndexMut};

use super::*;

const PAGE: usize = 512;
// If the original child is pruned, the remaining children stay ranked rather than being re-indexed.
const NO_BASE: Id = 1 << (Id::BITS - 1);

pub(super) const fn arena_bytes(nodes: usize) -> usize {
    let pages = nodes.div_ceil(PAGE);
    pages * (size_of::<[Node; PAGE]>() + 16) + pages.next_power_of_two() * size_of::<Box<[Node; PAGE]>>()
}

#[derive(Default)]
pub(super) struct Node {
    pub(super) fingerprint: Fingerprint,
    pub(super) parent: Id,
    first: Id,
    next: Id,
    prev: Id,
    pub(super) group: Option<Box<Group>>,
}

#[derive(Default)]
pub(super) struct Trie {
    pages: Vec<Box<[Node; PAGE]>>,
    // A path with no forks needs no child index. Only siblings need indexed lookup.
    pub(super) branches: BTreeMap<(Id, Fingerprint), Id>,
    free: Id,
    allocated: Id,
    pub(super) len: usize,
}

impl Index<Id> for Trie {
    type Output = Node;

    fn index(&self, id: Id) -> &Node {
        let pos = id as usize - 1;
        &self.pages[pos / PAGE][pos % PAGE]
    }
}

impl IndexMut<Id> for Trie {
    fn index_mut(&mut self, id: Id) -> &mut Node {
        let pos = id as usize - 1;
        &mut self.pages[pos / PAGE][pos % PAGE]
    }
}

impl Node {
    fn first(&self) -> Id {
        self.first & !NO_BASE
    }

    pub(super) fn base(&self) -> Id {
        if self.first & NO_BASE == 0 { self.first } else { 0 }
    }
}

impl Trie {
    fn allocate(&mut self, node: Node) -> Id {
        let id = if self.free == 0 {
            if (self.allocated as usize).is_multiple_of(PAGE) {
                self.pages.push(Box::new(std::array::from_fn(|_| Node::default())));
            }
            self.allocated += 1;
            self.allocated
        } else {
            let id = self.free;
            self.free = self[id].next;
            id
        };
        self[id] = node;
        self.len += 1;
        id
    }

    pub(super) fn contains(&self, id: Id) -> bool {
        id != 0 && id <= self.allocated
    }

    pub(super) fn root(&mut self) -> Id {
        self.allocate(Node::default())
    }

    /// Returns the deepest shared node and the length of its prefix.
    pub(super) fn walk(&self, mut id: Id, fingerprints: &[Fingerprint]) -> (Id, usize) {
        for (len, fp) in fingerprints.iter().enumerate() {
            let first = self[id].first();
            if first == 0 {
                return (id, len);
            }
            let child = &self[first];
            id = if child.next == 0 {
                if child.fingerprint != *fp {
                    return (id, len);
                }
                first
            } else if let Some(&next) = self.branches.get(&(id, *fp)) {
                next
            } else {
                return (id, len);
            };
        }
        (id, fingerprints.len())
    }

    pub(super) fn has_sides(&self, id: Id) -> bool {
        let first = self[id].first();
        first != 0 && (self[id].base() == 0 || self[first].next != 0)
    }

    pub(super) fn extend(&mut self, mut parent: Id, suffix: &[Fingerprint]) -> Id {
        for &fingerprint in suffix {
            let first = self[parent].first();
            let base = self[parent].base();
            let next = if base == 0 { first } else { self[base].next };
            let id = self.allocate(Node {
                fingerprint,
                parent,
                next,
                prev: base,
                ..Node::default()
            });
            if first != 0 {
                if self[first].next == 0 {
                    self.branches.insert((parent, self[first].fingerprint), first);
                }
                self.branches.insert((parent, fingerprint), id);
            }
            if next != 0 {
                self[next].prev = id;
            }
            if base == 0 {
                self[parent].first = id | (self[parent].first & NO_BASE);
            } else {
                self[base].next = id;
            }
            parent = id;
        }
        parent
    }

    /// Frees unused turns until another binding or branch still needs the path.
    pub(super) fn prune(&mut self, mut id: Id) -> bool {
        while self[id].first == 0 && self[id].group.is_none() {
            let Node {
                parent,
                fingerprint,
                prev,
                next,
                ..
            } = self[id];
            self[id].next = self.free;
            self.free = id;
            self.len -= 1;
            if parent == 0 {
                return true;
            }
            if prev != 0 || next != 0 {
                self.branches.remove(&(parent, fingerprint));
            }
            if prev == 0 {
                self[parent].first = if next == 0 { 0 } else { next | NO_BASE };
            } else {
                self[prev].next = next;
            }
            if next != 0 {
                self[next].prev = prev;
            }
            let first = self[parent].first();
            if first != 0 && self[first].next == 0 {
                self.branches.remove(&(parent, self[first].fingerprint));
            }
            id = parent;
        }
        false
    }

    pub(super) fn suffix(&self, mut id: Id, out: &mut [Fingerprint]) {
        for fp in out.iter_mut().rev() {
            *fp = self[id].fingerprint;
            id = self[id].parent;
        }
    }
}
