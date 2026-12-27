//! The matcher's group store: order, expiry sweep, adding and removing.

use super::*;

impl Matcher {
    /// Group IDs (creation order) whose group satisfies `keep`.
    pub(super) fn ordered_ids(&self, keep: impl Fn(&Group) -> bool) -> Vec<u64> {
        let mut ids: Vec<u64> = self.groups.iter().filter(|(_, g)| keep(g)).map(|(id, _)| *id).collect();
        ids.sort_unstable();
        ids
    }

    /// Go `prepareLocked`: an expiry sweep every 128 operations.
    pub(super) fn tick(&mut self, now: Instant) {
        self.operations += 1;
        if self.operations.is_multiple_of(128) {
            let expired = self.ordered_ids(|g| now >= g.expires);
            expired.into_iter().for_each(|id| {
                self.remove_group(id);
            });
        }
    }

    pub(super) fn next_access(&mut self) -> u64 {
        self.access += 1;
        self.access
    }

    pub(super) fn move_to_back(&mut self, id: u64) {
        let seq = self.next_lru;
        self.next_lru += 1;
        if let Some(group) = self.groups.get_mut(&id) {
            self.lru.remove(&group.lru);
            group.lru = seq;
            self.lru.insert(seq, id);
        }
    }

    pub(super) fn new_id(&mut self) -> u64 {
        self.next_group += 1;
        self.next_group
    }

    /// Go `addGroupLocked`: indexes the group, then evicts least recently used groups
    /// past the bounds. Returns the group's access generation.
    pub(super) fn add_group(&mut self, id: u64, mut group: Group) -> u64 {
        let ns = self.namespaces.entry(group.namespace.clone()).or_default();
        ns.groups.insert(group.key, id);
        for &prefix in &group.prefix_keys {
            ns.prefixes.entry(prefix).or_default().insert(group.key, id);
        }
        if let Some(tail) = tail_key(group.tail_window()) {
            ns.tails.entry(tail).or_default().insert(id);
        }
        if !group.parent.is_empty() {
            ns.children.entry(group.session.clone()).or_default().insert(id);
        }
        group.last_access = self.next_access();
        group.lru = self.next_lru;
        self.lru.insert(self.next_lru, id);
        self.next_lru += 1;
        self.group_count += 1;
        self.prefix_count += group.prefix_keys.len();
        let access = group.last_access;
        self.groups.insert(id, group);
        while self.group_count > self.limits.max_groups || self.prefix_count > self.limits.max_prefixes {
            let Some((_, &oldest)) = self.lru.first_key_value() else {
                break;
            };
            self.remove_group(oldest);
        }
        access
    }

    /// Go `removeGroupLocked`.
    pub(super) fn remove_group(&mut self, id: u64) -> Option<Group> {
        let group = self.groups.remove(&id)?;
        if let Some(ns) = self.namespaces.get_mut(&group.namespace) {
            if ns.groups.get(&group.key) == Some(&id) {
                ns.groups.remove(&group.key);
            }
            for prefix in &group.prefix_keys {
                if let Some(bucket) = ns.prefixes.get_mut(prefix) {
                    bucket.remove(&group.key);
                    if bucket.is_empty() {
                        ns.prefixes.remove(prefix);
                    }
                }
            }
            if let Some(tail) = tail_key(group.tail_window())
                && let Some(bucket) = ns.tails.get_mut(&tail)
            {
                bucket.remove(&id);
                if bucket.is_empty() {
                    ns.tails.remove(&tail);
                }
            }
            if let Some(ids) = ns.children.get_mut(&group.session) {
                ids.remove(&id);
                if ids.is_empty() {
                    ns.children.remove(&group.session);
                }
            }
            if ns.groups.is_empty() {
                self.namespaces.remove(&group.namespace);
            }
        }
        self.lru.remove(&group.lru);
        self.group_count = self.group_count.saturating_sub(1);
        self.prefix_count = self.prefix_count.saturating_sub(group.prefix_keys.len());
        Some(group)
    }
}
