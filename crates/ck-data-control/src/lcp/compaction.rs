//! Matching a compacted history to the group it came from.

use std::collections::HashSet;

use super::*;

/// How many sessions may tie for the longest overlap. One tail key alone cannot pass it
/// (`MAX_TAILS_PER_KEY`), so only a tail stitched from many conversations does.
const MAX_CANDIDATES: usize = 16;
/// How many entries of one tail bucket a lookup reads, expired ones included.
const MAX_TAIL_VISITS: usize = 64;
/// How many parents the lineage of a candidate is followed up.
const MAX_LINEAGE: usize = 32;

#[cfg(test)]
thread_local!(pub(super) static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// A group that compaction matching reads by its ID; tests count these.
fn visit(groups: &HashMap<u64, Group>, id: u64) -> Option<&Group> {
    #[cfg(test)]
    VISITED.set(VISITED.get() + 1);
    groups.get(&id)
}

/// The groups of a tail bucket that have not expired. `None` when more than
/// `MAX_TAILS_PER_KEY` are live, or when the bucket holds more than one lookup reads. The
/// expired ones that were read leave the bucket, so none is passed over twice; the sweep
/// takes the rest.
fn live_groups(bucket: &mut BTreeSet<u64>, groups: &HashMap<u64, Group>, now: Instant) -> Option<Vec<u64>> {
    let whole = bucket.len() <= MAX_TAIL_VISITS;
    let (mut live, mut expired) = (Vec::new(), Vec::new());
    for &id in bucket.iter().take(MAX_TAIL_VISITS) {
        if visit(groups, id).is_some_and(|g| now < g.expires) {
            live.push(id);
            if live.len() > MAX_TAILS_PER_KEY {
                break;
            }
        } else {
            expired.push(id);
        }
    }
    for id in expired {
        bucket.remove(&id);
    }
    (whole && live.len() <= MAX_TAILS_PER_KEY).then_some(live)
}

/// The compacted history that is looked up.
struct Compacted<'a> {
    /// How many turns the whole request has.
    turns: usize,
    tail: &'a [Fingerprint],
    environment: Option<Fingerprint>,
    min_prefix: usize,
    /// How many leading turns a stored conversation already shares.
    best_len: usize,
}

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
        let tail = if tails.is_empty() {
            owned = last_window(trajectory.fingerprints);
            &owned[..]
        } else {
            tails
        };
        let request = Compacted {
            turns: trajectory.fingerprints.len(),
            tail,
            environment,
            min_prefix,
            best_len,
        };
        let (candidates, prefix_length) = self.compaction_candidates(namespace, &request, now)?;
        let id = self.only_leaf(namespace, &candidates)?;
        let access = self.match_access(id, now, refresh);
        let group = &self.groups[&id];
        let (auth, parent) = (group.auth.clone(), group.session.clone());
        Some(Match {
            auth,
            session: compaction_session_id(namespace, &parent, trajectory.sequence()),
            parent,
            prefix_length,
            fork: false,
            compaction: true,
            node_kind: "compaction".into(),
            access,
            group: id,
        })
    }

    /// The groups, one per session, that share the longest run with the request's tail, and
    /// that run's length. `None` when there is none, or too many to tell apart.
    fn compaction_candidates(
        &mut self,
        namespace: &str,
        request: &Compacted<'_>,
        now: Instant,
    ) -> Option<(Vec<u64>, usize)> {
        let tail = request.tail;
        let ns = self.namespaces.get_mut(namespace)?;
        let mut candidates: Vec<u64> = Vec::new();
        let mut best_overlap = 0;
        for end in (MIN_COMPACTION_OVERLAP - 1..tail.len()).rev() {
            let key = [tail[end - 1], tail[end]];
            let Some(bucket) = ns.tails.get_mut(&key) else { continue };
            let live = live_groups(bucket, &self.groups, now);
            if bucket.is_empty() {
                ns.tails.remove(&key);
            }
            for id in live? {
                let group = &self.groups[&id];
                if group.environment != request.environment {
                    continue;
                }
                let parent_tail = group.tail_window();
                let t_len = parent_tail.len();
                let overlap = overlap(tail, parent_tail, end, t_len - 1);
                if overlap < best_overlap.max(MIN_COMPACTION_OVERLAP)
                    || !is_compaction_overlap(
                        request.turns,
                        tail.len(),
                        end,
                        group.fingerprints.len(),
                        t_len,
                        t_len - 1,
                        overlap,
                        request.min_prefix,
                        request.best_len,
                    )
                {
                    continue;
                }
                if overlap > best_overlap {
                    best_overlap = overlap;
                    candidates.clear();
                }
                let same_session = |&c: &u64| visit(&self.groups, c).is_some_and(|c| c.session == group.session);
                // One past the limit marks the tie as too wide; a longer overlap may still
                // replace it.
                if candidates.len() <= MAX_CANDIDATES && !candidates.iter().any(same_session) {
                    candidates.push(id);
                }
            }
        }
        (1..=MAX_CANDIDATES)
            .contains(&candidates.len())
            .then_some((candidates, best_overlap))
    }

    /// The one candidate that no other candidate descends from. Several unrelated lineages
    /// with the same overlap are ambiguous.
    fn only_leaf(&self, namespace: &str, candidates: &[u64]) -> Option<u64> {
        let ns = self.namespaces.get(namespace)?;
        let mut ancestors: HashSet<&str> = HashSet::new();
        for id in candidates {
            let mut session = self.groups[id].session.as_str();
            for _ in 0..MAX_LINEAGE {
                let Some(parent) = self.parent_session(ns, session) else {
                    break;
                };
                ancestors.insert(parent);
                session = parent;
            }
        }
        let mut leaves = candidates
            .iter()
            .copied()
            .filter(|id| !ancestors.contains(self.groups[id].session.as_str()));
        let leaf = leaves.next()?;
        leaves.next().is_none().then_some(leaf)
    }

    /// The session that `session` was forked or compacted from.
    fn parent_session(&self, ns: &Namespace, session: &str) -> Option<&str> {
        let id = *ns.children.get(session)?.first()?;
        Some(visit(&self.groups, id)?.parent.as_str())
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
