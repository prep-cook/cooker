//! Ordered binding indexes that can skip whole ranges by expiry.

use super::*;

type Key = (u32, u64);
type Tree = Option<Box<Rank>>;
pub(super) const BUCKET_BYTES: usize = 56;
pub(super) const ROW_BYTES: usize = 48;

#[cfg(test)]
thread_local!(pub(super) static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

// The tree is ordered by match rank. Each node also names the last group to expire below it.
pub(super) struct Rank {
    left: Tree,
    right: Tree,
    id: Id,
    last: Id,
    height: u8,
}

fn group(trie: &Trie, id: Id) -> &Group {
    trie[id].group.as_deref().expect("ranked binding")
}

#[derive(Clone, Copy)]
enum Order {
    Prefix,
    Birth,
}

impl Order {
    fn key(self, trie: &Trie, id: Id) -> Key {
        let g = group(trie, id);
        match self {
            Self::Prefix => (g.turns, g.last_access),
            Self::Birth => (0, g.born),
        }
    }
}

fn height(tree: &Tree) -> u8 {
    tree.as_ref().map_or(0, |node| node.height)
}

impl Rank {
    pub(super) fn best(&self, trie: &Trie, now: Instant) -> Option<Id> {
        #[cfg(test)]
        VISITS.set(VISITS.get() + 1);
        if group(trie, self.last).expires <= now {
            return None;
        }
        self.right
            .as_ref()
            .and_then(|right| right.best(trie, now))
            .or_else(|| (now < group(trie, self.id).expires).then_some(self.id))
            .or_else(|| self.left.as_ref().and_then(|left| left.best(trie, now)))
    }

    fn fix(&mut self, trie: &Trie) {
        self.height = 1 + height(&self.left).max(height(&self.right));
        self.last = [
            Some(self.id),
            self.left.as_ref().map(|l| l.last),
            self.right.as_ref().map(|r| r.last),
        ]
        .into_iter()
        .flatten()
        .max_by_key(|&id| group(trie, id).expires)
        .expect("at least this binding");
    }

    fn rotate_right(mut self: Box<Self>, trie: &Trie) -> Box<Self> {
        let mut root = self.left.take().expect("left-heavy rank");
        self.left = root.right.take();
        self.fix(trie);
        root.right = Some(self);
        root.fix(trie);
        root
    }

    fn rotate_left(mut self: Box<Self>, trie: &Trie) -> Box<Self> {
        let mut root = self.right.take().expect("right-heavy rank");
        self.right = root.left.take();
        self.fix(trie);
        root.left = Some(self);
        root.fix(trie);
        root
    }

    fn balance(mut self: Box<Self>, trie: &Trie) -> Box<Self> {
        if height(&self.left) > height(&self.right) + 1 {
            let left = self.left.take().expect("left-heavy rank");
            self.left = Some(if height(&left.left) < height(&left.right) {
                left.rotate_left(trie)
            } else {
                left
            });
            return self.rotate_right(trie);
        }
        if height(&self.right) > height(&self.left) + 1 {
            let right = self.right.take().expect("right-heavy rank");
            self.right = Some(if height(&right.left) > height(&right.right) {
                right.rotate_right(trie)
            } else {
                right
            });
            return self.rotate_left(trie);
        }
        self.fix(trie);
        self
    }

    fn insert(tree: Tree, trie: &Trie, order: Order, target: Key, id: Id) -> Box<Self> {
        #[cfg(test)]
        VISITS.set(VISITS.get() + 1);
        let Some(mut node) = tree else {
            return Box::new(Self {
                left: None,
                right: None,
                id,
                last: id,
                height: 1,
            });
        };
        let side = if target < order.key(trie, node.id) {
            &mut node.left
        } else {
            &mut node.right
        };
        *side = Some(Self::insert(side.take(), trie, order, target, id));
        node.balance(trie)
    }

    fn remove(mut self: Box<Self>, trie: &Trie, order: Order, target: Key) -> (Tree, bool) {
        #[cfg(test)]
        VISITS.set(VISITS.get() + 1);
        let side = match target.cmp(&order.key(trie, self.id)) {
            std::cmp::Ordering::Less => &mut self.left,
            std::cmp::Ordering::Greater => &mut self.right,
            std::cmp::Ordering::Equal => {
                let Some(right) = self.right.take() else {
                    return (self.left.take(), true);
                };
                if self.left.is_none() {
                    return (Some(right), true);
                }
                let (id, rest) = right.take_first(trie);
                self.id = id;
                self.right = rest;
                return (Some(self.balance(trie)), true);
            }
        };
        let Some(child) = side.take() else {
            return (Some(self), false);
        };
        let (child, removed) = child.remove(trie, order, target);
        *side = child;
        (Some(self.balance(trie)), removed)
    }

    fn take_first(mut self: Box<Self>, trie: &Trie) -> (Id, Tree) {
        #[cfg(test)]
        VISITS.set(VISITS.get() + 1);
        let Some(left) = self.left.take() else {
            return (self.id, self.right.take());
        };
        let (id, rest) = left.take_first(trie);
        self.left = rest;
        (id, Some(self.balance(trie)))
    }

    fn deadline_changed(&mut self, trie: &Trie, target: Key) {
        let side = match target.cmp(&Order::Birth.key(trie, self.id)) {
            std::cmp::Ordering::Less => self.left.as_mut(),
            std::cmp::Ordering::Greater => self.right.as_mut(),
            std::cmp::Ordering::Equal => None,
        };
        if let Some(child) = side {
            child.deadline_changed(trie, target);
        }
        self.fix(trie);
    }

    fn visit(&self, trie: &Trie, after: Option<Instant>, f: &mut impl FnMut(Id) -> bool) -> bool {
        if after.is_some_and(|after| group(trie, self.last).expires <= after) {
            return true;
        }
        self.left.as_ref().is_none_or(|left| left.visit(trie, after, f))
            && (after.is_some_and(|after| group(trie, self.id).expires <= after) || f(self.id))
            && self.right.as_ref().is_none_or(|right| right.visit(trie, after, f))
    }
}

// Most tail keys name one binding. Only shared keys need the expiry summary of a tree.
enum Bucket {
    One(Id),
    Many(Box<Rank>),
}

pub(super) struct BirthIndex<K> {
    buckets: BTreeMap<K, Bucket>,
    rows: usize,
}

impl<K> Default for BirthIndex<K> {
    fn default() -> Self {
        Self {
            buckets: BTreeMap::new(),
            rows: 0,
        }
    }
}

impl<K: Ord> BirthIndex<K> {
    pub(super) fn insert(&mut self, trie: &Trie, key: K, id: Id) {
        let target = Order::Birth.key(trie, id);
        match self.buckets.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Bucket::One(id));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let tree = match entry.insert(Bucket::One(id)) {
                    Bucket::One(old) => {
                        self.rows += 1;
                        Some(Rank::insert(None, trie, Order::Birth, Order::Birth.key(trie, old), old))
                    }
                    Bucket::Many(tree) => Some(tree),
                };
                self.rows += 1;
                entry.insert(Bucket::Many(Rank::insert(tree, trie, Order::Birth, target, id)));
            }
        }
    }

    pub(super) fn remove(&mut self, trie: &Trie, key: &K, id: Id) {
        let Some(entry) = self.buckets.get_mut(key) else { return };
        match entry {
            Bucket::One(old) if *old == id => {
                self.buckets.remove(key);
            }
            Bucket::One(_) => {}
            Bucket::Many(_) => {
                let Bucket::Many(tree) = std::mem::replace(entry, Bucket::One(id)) else {
                    unreachable!()
                };
                let (tree, removed) = tree.remove(trie, Order::Birth, Order::Birth.key(trie, id));
                let tree = tree.expect("shared index has at least two bindings");
                self.rows -= usize::from(removed);
                if tree.height == 1 {
                    self.rows -= 1;
                    *entry = Bucket::One(tree.id);
                } else {
                    *entry = Bucket::Many(tree);
                }
            }
        }
    }

    pub(super) fn deadline_changed(&mut self, trie: &Trie, key: &K, id: Id) {
        if let Some(Bucket::Many(tree)) = self.buckets.get_mut(key) {
            tree.deadline_changed(trie, Order::Birth.key(trie, id));
        }
    }

    pub(super) fn shared(&self) -> bool {
        self.rows != 0
    }

    pub(super) fn bytes(&self, bucket_bytes: usize) -> usize {
        self.buckets.len() * bucket_bytes + self.rows * ROW_BYTES
    }

    pub(super) fn visit(&self, trie: &Trie, key: &K, after: Option<Instant>, mut f: impl FnMut(Id) -> bool) {
        match self.buckets.get(key) {
            Some(Bucket::One(id)) if after.is_none_or(|after| after < group(trie, *id).expires) => {
                f(*id);
            }
            Some(Bucket::Many(tree)) => {
                tree.visit(trie, after, &mut f);
            }
            _ => {}
        }
    }
}

impl Store {
    pub(super) fn change_ranks(&mut self, id: Id, insert: bool) {
        let rank = Order::Prefix.key(&self.trie, id);
        let min = self.group(id).min_prefix;
        let mut child = id;
        // A newly split path keeps its original child as the base, so adding a side
        // branch never has to copy the bindings that were already below the prefix.
        for _ in min..rank.0 {
            let node = self.trie[child].parent;
            if self.trie[node].base() != child {
                let bucket = (node, min);
                let tree = self.ranks.remove(&bucket);
                let updated = if insert {
                    self.rank_rows += 1;
                    Some(Rank::insert(tree, &self.trie, Order::Prefix, rank, id))
                } else {
                    self.rank_rows -= 1;
                    let (tree, removed) = tree.expect("rank bucket").remove(&self.trie, Order::Prefix, rank);
                    debug_assert!(removed);
                    tree
                };
                if let Some(updated) = updated {
                    self.ranks.insert(bucket, updated);
                }
            }
            child = node;
        }
    }
}
