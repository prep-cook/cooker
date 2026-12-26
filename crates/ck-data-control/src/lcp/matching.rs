use super::*;

impl Matcher {
    /// Go `MatchFingerprintsWithContext`: the longest known prefix, a fork of it, or a
    /// compaction continuation.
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
        self.tick(now);
        // Before the chain is hashed: a new conversation has no namespace yet.
        if !self.namespaces.contains_key(namespace) {
            return None;
        }
        let (trajectory, tails, environment) = self.context(prepared)?;
        self.match_locked(
            namespace,
            &trajectory,
            &tails,
            environment,
            prepared.min_prefix,
            now,
            refresh,
        )
    }

    /// A dispatched sticky pick refreshes only the trajectory that was actually selected.
    pub(crate) fn refresh_match(&mut self, found: &mut Match, now: Instant) {
        if self.groups.get(&found.group).is_some_and(|group| now < group.expires) {
            found.access = self.match_access(found.group, now, true);
        }
    }

    pub(super) fn match_access(&mut self, id: u64, now: Instant, refresh: bool) -> u64 {
        if !refresh {
            return self.groups[&id].last_access;
        }
        let access = self.next_access();
        let group = self.groups.get_mut(&id).expect("indexed group");
        group.expires = now + self.limits.ttl;
        group.last_access = access;
        self.move_to_back(id);
        access
    }

    /// Go `matchLocked`: binary search for the longest live prefix.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn match_locked(
        &mut self,
        namespace: &str,
        trajectory: &Trajectory<'_>,
        tails: &[Fingerprint],
        environment: Option<Fingerprint>,
        min_prefix: usize,
        now: Instant,
        refresh: bool,
    ) -> Option<Match> {
        let (fingerprints, prefix_keys) = (trajectory.fingerprints, &trajectory.keys);
        if !self.namespaces.contains_key(namespace)
            || fingerprints.is_empty()
            || min_prefix == 0
            || min_prefix > fingerprints.len()
        {
            return None;
        }
        let (mut low, mut high) = (min_prefix, fingerprints.len());
        let mut best = None;
        let mut best_len = 0;
        while low <= high {
            let middle = low + (high - low) / 2;
            match self.newest_matching(namespace, &prefix_keys[middle - 1], &fingerprints[..middle], now) {
                Some(id) => {
                    best = Some(id);
                    best_len = middle;
                    low = middle + 1;
                }
                None => high = middle - 1,
            }
        }
        let Some(id) = best else {
            return self.match_compaction(namespace, trajectory, tails, environment, min_prefix, 0, now, refresh);
        };
        let access = self.match_access(id, now, refresh);
        let group = &self.groups[&id];
        let (mut session, mut parent, mut node_kind) =
            (group.session.clone(), group.parent.clone(), group.node_kind.clone());
        let (auth, group_compaction, group_len) = (group.auth.clone(), group.compaction, group.fingerprints.len());
        let mut fork = false;
        // A request that leaves the known trajectory after the common prefix is a fork,
        // unless it keeps a trailing run of the parent (an in-place compaction).
        if best_len < group_len && fingerprints.len() > best_len {
            if let Some(found) = self.match_compaction(
                namespace,
                trajectory,
                tails,
                environment,
                min_prefix,
                best_len,
                now,
                refresh,
            ) {
                return Some(found);
            }
            fork = true;
            node_kind = "fork".into();
            parent = session_id(namespace, prefix_keys[best_len - 1]);
            session = session_id(namespace, prefix_keys[best_len]);
        }
        Some(Match {
            auth,
            session,
            parent,
            prefix_length: best_len,
            fork,
            compaction: group_compaction && !fork,
            node_kind,
            access,
            group: id,
        })
    }

    /// Go `newestMatchingGroup`: the longest live trajectory with this exact prefix,
    /// most recently accessed first.
    fn newest_matching(
        &self,
        namespace: &str,
        prefix: &PrefixKey,
        fingerprints: &[Fingerprint],
        now: Instant,
    ) -> Option<u64> {
        let bucket = self.namespaces.get(namespace)?.prefixes.get(prefix)?;
        let mut best: Option<&Group> = None;
        let mut best_id = None;
        for id in bucket.values() {
            let Some(group) = self.groups.get(id) else { continue };
            if now >= group.expires
                || group.min_prefix > fingerprints.len()
                || group.fingerprints.len() < fingerprints.len()
                || group.fingerprints[..fingerprints.len()] != *fingerprints
            {
                continue;
            }
            let better = match best {
                None => true,
                Some(b) => {
                    group.fingerprints.len() > b.fingerprints.len()
                        || (group.fingerprints.len() == b.fingerprints.len()
                            && (group.last_access > b.last_access
                                || (group.last_access == b.last_access && group.expires > b.expires)))
                }
            };
            if better {
                best = Some(group);
                best_id = Some(*id);
            }
        }
        best_id
    }
}
