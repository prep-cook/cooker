use super::*;

impl Matcher {
    /// The longest known prefix, a fork of it, or a compaction continuation.
    pub fn find(&mut self, namespace: &str, prepared: &Prepared, now: Instant) -> Option<Match> {
        self.find_for_selection(namespace, prepared, now, true)
    }

    pub(crate) fn find_for_selection(
        &mut self,
        namespace: &str,
        prepared: &Prepared,
        now: Instant,
        refresh: bool,
    ) -> Option<Match> {
        if namespace.is_empty() || !prepared.usable() {
            return None;
        }
        let trajectory = self.context(prepared);
        let store = self.store.as_mut()?;
        store.tick(now);
        let root = *store.namespaces.get(namespace)?;
        let t = trajectory?;
        let path = store.trie.walk(root, t.fingerprints);
        store.match_locked(namespace, root, path, &t, now, self.limits.ttl, refresh)
    }

    /// A dispatched sticky pick refreshes only the trajectory that was actually selected.
    pub(crate) fn refresh_match(&mut self, found: &mut Match, now: Instant) {
        if let Some(store) = &mut self.store
            && store.trie.contains(found.group)
            && store.trie[found.group]
                .group
                .as_ref()
                .is_some_and(|g| g.born <= found.access && store.live_since(now) < g.expires)
        {
            found.access = store.match_access(found.group, now, self.limits.ttl, true);
        }
    }
}

impl Store {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn match_locked(
        &mut self,
        namespace: &str,
        root: Id,
        path: (Id, usize),
        t: &Trajectory<'_>,
        now: Instant,
        ttl: Duration,
        refresh: bool,
    ) -> Option<Match> {
        let Some((id, len)) = self.best_prefix(path, t, self.live_since(now)) else {
            return self.match_compaction(namespace, root, t, 0, now, ttl, refresh);
        };
        let access = self.match_access(id, now, ttl, refresh);
        let group = self.group(id);
        let mut found = Match {
            auth: group.binding.auth.to_string(),
            session: group.binding.session.to_string(),
            parent: group.binding.parent.to_string(),
            prefix_length: len,
            compaction: group.binding.compaction,
            node_kind: group.binding.kind().into(),
            access,
            group: id,
            ..Match::default()
        };
        if len < group.turns as usize && len < t.fingerprints.len() {
            if let Some(compacted) = self.match_compaction(namespace, root, t, len, now, ttl, refresh) {
                return Some(compacted);
            }
            found.fork = true;
            found.compaction = false;
            found.node_kind = "fork".into();
            let mut keys = chain(&t.fingerprints[..=len]).skip(len - 1);
            found.parent = session_id(namespace, keys.next().expect("parent prefix"));
            found.session = session_id(namespace, keys.next().expect("fork prefix"));
        }
        Some(found)
    }

    fn best_prefix(&self, (mut node, len): (Id, usize), t: &Trajectory<'_>, now: Instant) -> Option<(Id, usize)> {
        if len < t.min_prefix {
            return None;
        }
        let deepest = self.newest_matching(node, len, now);
        if let Some(id) = deepest
            && self.group(id).min_prefix as usize <= t.min_prefix
        {
            return Some((id, len));
        }
        // An expired binding or a different minimum prefix can leave a hole in the path.
        let mut path = vec![0; len + 1];
        for id in path[t.min_prefix..].iter_mut().rev() {
            *id = node;
            node = self.trie[node].parent;
        }
        let (mut low, mut high) = (t.min_prefix, t.fingerprints.len());
        let mut best = None;
        while low <= high {
            let middle = low + (high - low) / 2;
            let matched = match middle.cmp(&len) {
                std::cmp::Ordering::Less => self.newest_matching(path[middle], middle, now),
                std::cmp::Ordering::Equal => deepest,
                std::cmp::Ordering::Greater => None,
            };
            if let Some(id) = matched {
                best = Some((id, middle));
                low = middle + 1;
            } else {
                high = middle - 1;
            }
        }
        best
    }

    /// The longest live trajectory wins, then the most recently used one of that length.
    fn newest_matching(&self, mut node: Id, len: usize, now: Instant) -> Option<Id> {
        let mut best = None;
        while node != 0 {
            #[cfg(test)]
            ranks::VISITS.set(ranks::VISITS.get() + 1);
            if let Some(group) = &self.trie[node].group
                && group.min_prefix as usize <= len
                && now < group.expires
            {
                best = best.max(Some((group.turns, group.last_access, node)));
            }
            if self.trie.has_sides(node) {
                for (_, bucket) in self.ranks.range((node, 0)..=(node, len as u32)) {
                    if let Some(id) = bucket.best(&self.trie, now) {
                        let group = self.group(id);
                        best = best.max(Some((group.turns, group.last_access, id)));
                    }
                }
            }
            node = self.trie[node].base();
        }
        best.map(|(_, _, id)| id)
    }
}
