//! Matching a compacted history to the group it came from.

use super::*;

impl Matcher {
    /// Go `matchCompactionLocked`: the one lineage leaf whose tail the request's tail
    /// continues after its history was summarized or truncated.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn match_compaction(
        &mut self,
        namespace: &str,
        trajectory: &Trajectory<'_>,
        tails: &[Fingerprint],
        environment: Option<Fingerprint>,
        min_prefix: usize,
        best_len: usize,
        now: Instant,
        refresh: bool,
    ) -> Option<Match> {
        let owned;
        let candidate_tail = if tails.is_empty() {
            owned = last_window(trajectory.fingerprints);
            &owned[..]
        } else {
            tails
        };
        let n = candidate_tail.len();
        if n < MIN_COMPACTION_OVERLAP {
            return None;
        }
        let mut candidates: Vec<u64> = Vec::new();
        let mut best_overlap = 0;
        let mut overflow = false;
        for end in (MIN_COMPACTION_OVERLAP - 1..n).rev() {
            let key = [candidate_tail[end - 1], candidate_tail[end]];
            let ns = self.namespaces.get_mut(namespace)?;
            let Some(bucket) = ns.tails.get_mut(&key) else { continue };
            // Lazily prune expired groups from the bucket.
            let groups = &self.groups;
            bucket.retain(|id| groups.get(id).is_some_and(|g| now < g.expires));
            if bucket.is_empty() {
                ns.tails.remove(&key);
                continue;
            }
            if bucket.len() > MAX_TAILS_PER_KEY {
                overflow = true;
                continue;
            }
            for id in bucket.iter() {
                let group = &groups[id];
                if group.environment != environment {
                    continue;
                }
                let parent_tail = group.tail_window();
                let t_len = parent_tail.len();
                if t_len < MIN_COMPACTION_OVERLAP {
                    continue;
                }
                let overlap = overlap(candidate_tail, parent_tail, end, t_len - 1);
                if overlap >= MIN_COMPACTION_OVERLAP
                    && is_compaction_overlap(
                        trajectory.fingerprints.len(),
                        n,
                        end,
                        group.fingerprints.len(),
                        t_len,
                        t_len - 1,
                        overlap,
                        min_prefix,
                        best_len,
                    )
                {
                    if overlap > best_overlap {
                        best_overlap = overlap;
                        candidates = vec![*id];
                    } else if overlap == best_overlap && !candidates.iter().any(|c| groups[c].session == group.session)
                    {
                        candidates.push(*id);
                    }
                }
            }
        }
        if overflow || candidates.is_empty() {
            return None;
        }
        let leaves: Vec<u64> = candidates
            .iter()
            .copied()
            .filter(|c1| {
                let s1 = &self.groups[c1].session;
                !candidates.iter().any(|c2| {
                    let s2 = &self.groups[c2].session;
                    s1 != s2 && self.is_ancestor(namespace, s1, s2)
                })
            })
            .collect();
        // Several unrelated lineages with the same overlap are ambiguous.
        let [id] = leaves[..] else { return None };
        let access = self.match_access(id, now, refresh);
        let group = &self.groups[&id];
        let (auth, parent) = (group.auth.clone(), group.session.clone());
        Some(Match {
            auth,
            session: compaction_session_id(namespace, &parent, trajectory.sequence()),
            parent,
            prefix_length: best_overlap,
            fork: false,
            compaction: true,
            node_kind: "compaction".into(),
            access,
            group: id,
        })
    }

    /// Go `isAncestorSession`: walks parent links (at most 32) from `descendant`.
    fn is_ancestor(&self, namespace: &str, ancestor: &str, descendant: &str) -> bool {
        let Some(ns) = self.namespaces.get(namespace) else {
            return false;
        };
        if ancestor.is_empty() || descendant.is_empty() || ancestor == descendant {
            return false;
        }
        let mut ids: Vec<u64> = ns.groups.values().copied().collect();
        ids.sort_unstable();
        let mut current = descendant.to_owned();
        for _ in 0..32 {
            let parent = ids
                .iter()
                .filter_map(|id| self.groups.get(id))
                .find(|g| g.session == current && !g.parent.is_empty())
                .map(|g| g.parent.clone());
            let Some(parent) = parent else { return false };
            if parent == ancestor {
                return true;
            }
            current = parent;
        }
        false
    }
}

/// Go `calculateOverlap`: the common run ending at both positions, at most 32.
fn overlap(candidate: &[Fingerprint], parent: &[Fingerprint], candidate_end: usize, parent_end: usize) -> usize {
    let mut overlap = 0;
    while overlap < PROBE_WINDOW
        && candidate_end >= overlap
        && parent_end >= overlap
        && candidate[candidate_end - overlap] == parent[parent_end - overlap]
    {
        overlap += 1;
    }
    overlap
}

/// Go `isCompactionOverlap`, in Go's signed arithmetic.
#[allow(clippy::too_many_arguments)]
fn is_compaction_overlap(
    full_candidate: usize,
    candidate_tail: usize,
    candidate_end: usize,
    full_parent: usize,
    parent_tail: usize,
    parent_end: usize,
    overlap: usize,
    min_prefix: usize,
    best_len: usize,
) -> bool {
    let [
        full_candidate,
        candidate_tail,
        candidate_end,
        full_parent,
        parent_tail,
        parent_end,
        overlap,
        min_prefix,
        best_len,
    ] = [
        full_candidate,
        candidate_tail,
        candidate_end,
        full_parent,
        parent_tail,
        parent_end,
        overlap,
        min_prefix,
        best_len,
    ]
    .map(|v| v as i64);
    let candidate_start_in_tail = candidate_end - overlap + 1;
    let parent_start = full_parent - 1 - (parent_tail - 1 - parent_end) - overlap + 1;
    let allowed_start = min_prefix.max(best_len + 1);
    if candidate_start_in_tail > 0 {
        let candidate_start = full_candidate - 1 - (candidate_tail - 1 - candidate_end) - overlap + 1;
        if candidate_start > allowed_start {
            return false;
        }
    }
    // History was reduced: early candidate turns were summarized, or early parent turns
    // were truncated away.
    candidate_end - overlap + 1 > 0 || parent_start > 0
}
