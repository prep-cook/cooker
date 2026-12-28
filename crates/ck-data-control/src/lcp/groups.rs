//! Binding order, expiry and admission to the matcher's memory budget.

use super::*;

pub(super) const MAX_NODES: usize = 425_000;
// Reserve the arena, including page rounding, one incoming path and the index roots.
const ARENA_RESERVE: usize = 24_500_000;
const MAX_OTHER_BYTES: usize = 64_000_000 - ARENA_RESERVE;
const _: () = assert!(trie::arena_bytes(MAX_NODES + MAX_TURNS + 1) < ARENA_RESERVE);
// A non-root B-tree node holds at least five rows. The charges cover that
// occupancy, child pointers and allocation overhead; the arena reserve covers the roots.
const NAMESPACE_ROW: usize = 64;
const BRANCH_ROW: usize = 112;
const SWEEP_BATCH: usize = 8;
const NODE_HEADROOM: usize = 20_000;
const EVICTION_BATCH: usize = 8;

#[cfg(test)]
thread_local!(pub(super) static SWEEP_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

const TAIL_ROW: usize = 64;
const EXTRA_TAIL_ROW: usize = 56;
const CHILD_ROW: usize = 104;

const fn allocation(bytes: usize) -> usize {
    (bytes + 16).next_multiple_of(16)
}

impl Binding {
    fn bytes(&self) -> usize {
        allocation(size_of::<Self>() + 2 * size_of::<usize>())
            + allocation(self.auth.len())
            + allocation(self.session.len() + 2 * size_of::<usize>())
            + allocation(self.parent.len() + 2 * size_of::<usize>())
    }

    fn matching(&self) -> Match {
        Match {
            session: self.session.to_string(),
            parent: self.parent.to_string(),
            fork: self.fork,
            compaction: self.compaction,
            node_kind: self.kind().into(),
            ..Match::default()
        }
    }
}

impl Store {
    pub(super) fn group(&self, id: Id) -> &Group {
        self.trie[id].group.as_deref().expect("indexed binding")
    }

    fn group_mut(&mut self, id: Id) -> &mut Group {
        self.trie[id].group.as_deref_mut().expect("indexed binding")
    }

    pub(super) fn tick(&mut self, now: Instant) {
        self.operations = self.operations.wrapping_add(1);
        if self.operations.is_multiple_of(128) {
            self.sweep_at = Some(self.sweep_at.map_or(now, |at| at.max(now)));
        }
        if let Some(at) = self.sweep_at {
            self.sweep(at);
        }
        // Old bindings can sit on inner nodes, where removing them frees no nodes.
        for _ in 0..EVICTION_BATCH {
            if self.trie.len <= MAX_NODES - NODE_HEADROOM {
                break;
            }
            self.remove_group(self.oldest);
        }
    }

    fn sweep(&mut self, at: Instant) {
        for _ in 0..SWEEP_BATCH {
            let id = self.first_expiry;
            if id == 0 {
                self.sweep_at = None;
                return;
            }
            #[cfg(test)]
            SWEEP_VISITS.set(SWEEP_VISITS.get() + 1);
            if at < self.group(id).expires {
                self.sweep_at = None;
                return;
            }
            self.remove_group(id);
        }
    }

    pub(super) fn live_since(&self, now: Instant) -> Instant {
        self.sweep_at.map_or(now, |at| at.max(now))
    }

    fn link_expiry(&mut self, id: Id) {
        let deadline = self.group(id).expires;
        let (mut prev, mut next) = (self.last_expiry, 0);
        // Callers read the clock before they take the lock, so a deadline can be slightly older.
        while prev != 0 && deadline < self.group(prev).expires {
            (prev, next) = (self.group(prev).expiry_prev, prev);
        }
        self.join_expiry(prev, id);
        self.join_expiry(id, next);
    }

    fn unlink_expiry(&mut self, id: Id) {
        let Group {
            expiry_prev: prev,
            expiry_next: next,
            ..
        } = *self.group(id);
        self.join_expiry(prev, next);
    }

    fn join_expiry(&mut self, prev: Id, next: Id) {
        if prev == 0 {
            self.first_expiry = next;
        } else {
            self.group_mut(prev).expiry_next = next;
        }
        if next == 0 {
            self.last_expiry = prev;
        } else {
            self.group_mut(next).expiry_prev = prev;
        }
    }

    pub(super) fn retain(&mut self, keep: impl Fn(&Group) -> bool) {
        let mut id = self.oldest;
        while id != 0 {
            let group = self.group(id);
            let next = group.next;
            if !keep(group) {
                self.remove_group(id);
            }
            id = next;
        }
    }

    fn next_access(&mut self) -> u64 {
        self.access += 1;
        self.access
    }

    pub(super) fn match_access(&mut self, id: Id, now: Instant, ttl: Duration, refresh: bool) -> u64 {
        if !refresh {
            return self.group(id).last_access;
        }
        let access = self.next_access();
        let expiry = now + ttl;
        self.change_ranks(id, false);
        self.unlink_expiry(id);
        let changed = self.group(id).expires != expiry;
        let group = self.group_mut(id);
        group.expires = expiry;
        group.last_access = access;
        self.link_expiry(id);
        if self.newest != id {
            self.unlink(id);
            self.push_back(id);
        }
        self.change_ranks(id, true);
        if changed && (self.tails.shared() || self.children.shared()) {
            self.recheck_compaction(id);
        }
        access
    }

    fn recheck_compaction(&mut self, id: Id) {
        let binding = &self.trie[id].group.as_ref().expect("indexed binding").binding;
        let root = self.namespaces[&binding.namespace];
        if self.tails.shared()
            && let Some(tail) = self.tail_key(id)
        {
            let hash = self.tail_hash(root, tail);
            self.tails.deadline_changed(&self.trie, &hash, id);
        }
        if self.children.shared() && !binding.parent.is_empty() {
            self.children
                .deadline_changed(&self.trie, &(root, binding.session.clone()), id);
        }
    }

    fn unlink(&mut self, id: Id) {
        let Group { prev, next, .. } = *self.group(id);
        if prev == 0 {
            self.oldest = next;
        } else {
            self.group_mut(prev).next = next;
        }
        if next == 0 {
            self.newest = prev;
        } else {
            self.group_mut(next).prev = prev;
        }
    }

    fn push_back(&mut self, id: Id) {
        let prev = self.newest;
        if prev == 0 {
            self.oldest = id;
        } else {
            self.group_mut(prev).next = id;
        }
        self.newest = id;
        let group = self.group_mut(id);
        group.prev = prev;
        group.next = 0;
    }

    fn root(&mut self, namespace: &str) -> (Id, Arc<str>) {
        if let Some((name, &root)) = self.namespaces.get_key_value(namespace) {
            return (root, name.clone());
        }
        let name: Arc<str> = namespace.into();
        let root = self.trie.root();
        self.bytes += allocation(name.len() + 2 * size_of::<usize>());
        self.namespaces.insert(name.clone(), root);
        (root, name)
    }

    pub(super) fn exact(&self, namespace: &str, fingerprints: &[Fingerprint]) -> Option<(Id, Id)> {
        let root = *self.namespaces.get(namespace)?;
        let (id, len) = self.trie.walk(root, fingerprints);
        (len == fingerprints.len() && self.trie[id].group.is_some()).then_some((root, id))
    }

    pub(super) fn tail_at<'a>(&'a self, id: Id, scratch: &'a mut [Fingerprint; PROBE_WINDOW]) -> &'a [Fingerprint] {
        let group = self.group(id);
        if let Some(tail) = self.extra_tails.get(&id) {
            return tail;
        }
        let tail = &mut scratch[..(group.turns as usize).min(PROBE_WINDOW)];
        self.trie.suffix(id, tail);
        tail
    }

    pub(super) fn tail_key(&self, id: Id) -> Option<TailKey> {
        let group = self.group(id);
        if let Some(tail) = self.extra_tails.get(&id) {
            return tail.last_chunk().copied();
        }
        (group.turns >= 2).then(|| [self.trie[self.trie[id].parent].fingerprint, self.trie[id].fingerprint])
    }

    pub(super) fn tail_hash(&self, root: Id, tail: TailKey) -> u64 {
        self.tail_hash.hash_one((root, tail))
    }

    fn add_group(&mut self, root: Id, id: Id, group: Box<Group>, t: &Trajectory<'_>, limits: Limits) -> u64 {
        let access = group.last_access;
        let extra = t.extra_tail();
        if !extra.is_empty() {
            self.bytes += allocation(size_of_val(extra));
            self.extra_tails.insert(id, extra.into());
        }
        self.bytes += allocation(size_of::<Group>());
        if Arc::strong_count(&group.binding) == 1 {
            self.bytes += group.binding.bytes();
        }
        self.group_count += 1;
        self.prefix_count += group.turns as usize;
        let child = (!group.binding.parent.is_empty()).then(|| (root, group.binding.session.clone()));
        self.trie[id].group = Some(group);
        if let Some(child) = child {
            self.children.insert(&self.trie, child, id);
        }
        if let Some(tail) = t.tails.last_chunk().copied() {
            let hash = self.tail_hash(root, tail);
            self.tails.insert(&self.trie, hash, id);
        }
        self.link_expiry(id);
        self.push_back(id);
        self.change_ranks(id, true);
        self.evict(limits);
        access
    }

    fn evict(&mut self, limits: Limits) {
        while self.over_budget(limits) {
            self.remove_group(self.oldest);
        }
    }

    fn over_budget(&self, limits: Limits) -> bool {
        self.group_count > limits.max_groups
            || self.prefix_count > limits.max_prefixes
            || self.trie.len > MAX_NODES
            || self.charged_bytes() > MAX_OTHER_BYTES
    }

    fn charged_bytes(&self) -> usize {
        self.bytes
            + self.namespaces.len() * NAMESPACE_ROW
            + self.trie.branches.len() * BRANCH_ROW
            + self.ranks.len() * ranks::BUCKET_BYTES
            + self.rank_rows * ranks::ROW_BYTES
            + self.tails.bytes(TAIL_ROW)
            + self.children.bytes(CHILD_ROW)
            + self.extra_tails.len() * EXTRA_TAIL_ROW
    }

    fn take_group(&mut self, root: Id, id: Id) -> Box<Group> {
        if let Some(tail) = self.tail_key(id) {
            let hash = self.tail_hash(root, tail);
            self.tails.remove(&self.trie, &hash, id);
        }
        self.change_ranks(id, false);
        self.unlink_expiry(id);
        self.unlink(id);
        let binding = &self.trie[id].group.as_ref().expect("indexed binding").binding;
        if !binding.parent.is_empty() {
            self.children.remove(&self.trie, &(root, binding.session.clone()), id);
        }
        let group = self.trie[id].group.take().expect("indexed binding");
        if let Some(extra) = self.extra_tails.remove(&id) {
            self.bytes -= allocation(size_of_val(&*extra));
        }
        self.bytes -= allocation(size_of::<Group>());
        if Arc::strong_count(&group.binding) == 1 {
            self.bytes -= group.binding.bytes();
        }
        self.group_count -= 1;
        self.prefix_count -= group.turns as usize;
        group
    }

    pub(super) fn remove_group(&mut self, id: Id) {
        let root = self.namespaces[&self.group(id).binding.namespace];
        let group = self.take_group(root, id);
        if self.trie.prune(id) {
            self.bytes -= allocation(group.binding.namespace.len() + 2 * size_of::<usize>());
            self.namespaces.remove(&group.binding.namespace);
        }
        if self.group_count == 0 {
            self.trie = Trie::default();
        }
    }

    fn replace_binding(old: &Arc<Binding>, auth: &str, environment: Option<Fingerprint>) -> Arc<Binding> {
        if old.auth.as_ref() != auth || old.environment != environment {
            Arc::new(Binding {
                auth: auth.into(),
                environment,
                namespace: old.namespace.clone(),
                session: old.session.clone(),
                parent: old.parent.clone(),
                fork: old.fork,
                compaction: old.compaction,
                kind: old.kind,
            })
        } else {
            old.clone()
        }
    }

    pub(super) fn touch(
        &mut self,
        root: Id,
        id: Id,
        t: &Trajectory<'_>,
        auth: &str,
        now: Instant,
        limits: Limits,
    ) -> bool {
        if self.group(id).binding.auth.as_ref() != auth {
            return false;
        }
        self.match_access(id, now, limits.ttl, true);
        if self.extra_tails.get(&id).map_or(&[][..], Box::as_ref) != t.extra_tail() {
            let mut group = self.take_group(root, id);
            group.binding = Self::replace_binding(&group.binding, auth, t.environment);
            group.last_access = self.next_access();
            self.add_group(root, id, group, t, limits);
        } else if self.group(id).binding.environment != t.environment {
            let binding = Self::replace_binding(&self.group(id).binding, auth, t.environment);
            self.bytes += binding.bytes();
            let old = std::mem::replace(&mut self.group_mut(id).binding, binding);
            if Arc::strong_count(&old) == 1 {
                self.bytes -= old.bytes();
            }
            self.evict(limits);
        }
        true
    }

    fn rebind(&mut self, root: Id, id: Id, t: &Trajectory<'_>, auth: &str, now: Instant, limits: Limits) -> Match {
        let mut group = self.take_group(root, id);
        group.binding = Self::replace_binding(&group.binding, auth, t.environment);
        group.min_prefix = t.min_prefix as u32;
        group.expires = now + limits.ttl;
        self.next_access();
        group.last_access = self.next_access();
        group.born = group.last_access;
        let mut bound = group.binding.matching();
        bound.access = self.add_group(root, id, group, t, limits);
        bound
    }

    pub(super) fn bind(
        &mut self,
        namespace: &str,
        t: &Trajectory<'_>,
        auth: &str,
        now: Instant,
        limits: Limits,
    ) -> Match {
        let mut path = self
            .namespaces
            .get(namespace)
            .map(|&root| (root, self.trie.walk(root, t.fingerprints)));
        if let Some((root, (id, len))) = path
            && len == t.fingerprints.len()
            && self.trie[id].group.is_some()
        {
            if self.live_since(now) < self.group(id).expires {
                return self.rebind(root, id, t, auth, now, limits);
            }
            self.remove_group(id);
            path = self
                .namespaces
                .get(namespace)
                .map(|&root| (root, self.trie.walk(root, t.fingerprints)));
        }
        let mut bound = path
            .and_then(|(root, path)| self.match_locked(namespace, root, path, t, now, limits.ttl, true))
            .unwrap_or_default();
        let (root, name) = self.root(namespace);
        if bound.session.is_empty() {
            bound.session = session_id(namespace, sequence_key(&t.fingerprints[..t.min_prefix]));
        }
        let binding = self.binding(name, &bound, auth, t.environment);
        let (end, len) = path.map_or((root, 0), |(_, end)| end);
        let id = self.trie.extend(end, &t.fingerprints[len..]);
        self.next_access();
        let born = self.next_access();
        let group = Box::new(Group {
            binding,
            expires: now + limits.ttl,
            last_access: born,
            born,
            turns: t.fingerprints.len() as u32,
            min_prefix: t.min_prefix as u32,
            prev: 0,
            next: 0,
            expiry_prev: 0,
            expiry_next: 0,
        });
        bound.access = self.add_group(root, id, group, t, limits);
        bound.auth = String::new();
        bound.prefix_length = 0;
        bound
    }

    fn binding(
        &self,
        namespace: Arc<str>,
        found: &Match,
        auth: &str,
        environment: Option<Fingerprint>,
    ) -> Arc<Binding> {
        if found.group != 0 {
            let binding = &self.group(found.group).binding;
            if binding.auth.as_ref() == auth
                && binding.environment == environment
                && binding.session.as_ref() == found.session
                && binding.parent.as_ref() == found.parent
                && binding.fork == found.fork
                && binding.compaction == found.compaction
                && binding.kind() == found.node_kind
            {
                return binding.clone();
            }
        }
        Arc::new(Binding {
            namespace,
            auth: auth.into(),
            session: found.session.as_str().into(),
            parent: found.parent.as_str().into(),
            fork: found.fork,
            compaction: found.compaction,
            environment,
            kind: NodeKind::from_match(found),
        })
    }
}
