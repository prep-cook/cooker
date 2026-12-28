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

impl Store {
    /// The one lineage leaf whose tail the request's tail continues after compaction.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn match_compaction(
        &mut self,
        namespace: &str,
        root: Id,
        t: &Trajectory<'_>,
        best_len: usize,
        now: Instant,
        ttl: Duration,
        refresh: bool,
    ) -> Option<Match> {
        let request = Compacted {
            turns: t.fingerprints.len(),
            tail: t.tails,
            environment: t.environment,
            min_prefix: t.min_prefix,
            best_len,
        };
        let (candidates, prefix_length) = self.compaction_candidates(namespace, root, &request, now)?;
        let id = self.only_leaf(root, &candidates)?;
        let access = self.match_access(id, now, ttl, refresh);
        let group = self.group(id);
        let (auth, parent) = (group.binding.auth.to_string(), group.binding.session.to_string());
        Some(Match {
            auth,
            session: compaction_session_id(namespace, &parent, sequence_key(t.fingerprints)),
            parent,
            prefix_length,
            fork: false,
            compaction: true,
            node_kind: "compaction".into(),
            access,
            group: id,
        })
    }

    fn visit(&self, id: Id) -> &Group {
        #[cfg(test)]
        VISITED.set(VISITED.get() + 1);
        self.group(id)
    }

    /// Reads only a bounded number of groups that share this pair. Expired entries
    /// leave the tail index, so the next lookup does not read them again.
    fn live_groups(&mut self, namespace: &str, root: Id, pair: TailKey, now: Instant) -> Option<Vec<Id>> {
        let hash = self.tail_hash(root, pair);
        let (mut live, mut expired) = (Vec::new(), Vec::new());
        let mut whole = true;
        self.tails.visit(&self.trie, &hash, self.sweep_at, |id| {
            if self.group(id).binding.namespace.as_ref() != namespace || self.tail_key(id) != Some(pair) {
                return true;
            }
            if live.len() + expired.len() == MAX_TAIL_VISITS {
                whole = false;
                return false;
            }
            if now < self.visit(id).expires {
                live.push(id);
                live.len() <= MAX_TAILS_PER_KEY
            } else {
                expired.push(id);
                true
            }
        });
        for id in expired {
            self.tails.remove(&self.trie, &hash, id);
        }
        (whole && live.len() <= MAX_TAILS_PER_KEY).then_some(live)
    }

    /// The groups, one per session, that share the longest run with the request's tail, and
    /// that run's length. `None` when there is none, or too many to tell apart.
    fn compaction_candidates(
        &mut self,
        namespace: &str,
        root: Id,
        request: &Compacted<'_>,
        now: Instant,
    ) -> Option<(Vec<Id>, usize)> {
        let tail = request.tail;
        let mut candidates: Vec<Id> = Vec::new();
        let mut best_overlap = 0;
        for end in (MIN_COMPACTION_OVERLAP - 1..tail.len()).rev() {
            let key = [tail[end - 1], tail[end]];
            for id in self.live_groups(namespace, root, key, now)? {
                let group = self.group(id);
                if group.binding.environment != request.environment {
                    continue;
                }
                let mut scratch = [[0; 32]; PROBE_WINDOW];
                let parent_tail = self.tail_at(id, &mut scratch);
                let t_len = parent_tail.len();
                let overlap = overlap(tail, parent_tail, end, t_len - 1);
                if overlap < best_overlap.max(MIN_COMPACTION_OVERLAP)
                    || !is_compaction_overlap(
                        request.turns,
                        tail.len(),
                        end,
                        group.turns as usize,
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
                let same_session = |&c: &Id| self.visit(c).binding.session == group.binding.session;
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
    fn only_leaf(&self, root: Id, candidates: &[Id]) -> Option<Id> {
        let mut ancestors: HashSet<&str> = HashSet::new();
        for id in candidates {
            let mut session = &self.group(*id).binding.session;
            for _ in 0..MAX_LINEAGE {
                let Some(parent) = self.parent_session(root, session) else {
                    break;
                };
                ancestors.insert(parent.as_ref());
                session = parent;
            }
        }
        let mut leaves = candidates
            .iter()
            .copied()
            .filter(|id| !ancestors.contains(self.group(*id).binding.session.as_ref()));
        let leaf = leaves.next()?;
        leaves.next().is_none().then_some(leaf)
    }

    /// The session that `session` was forked or compacted from.
    fn parent_session(&self, root: Id, session: &Arc<str>) -> Option<&Arc<str>> {
        let mut parent = None;
        self.children
            .visit(&self.trie, &(root, session.clone()), self.sweep_at, |id| {
                parent = Some(&self.visit(id).binding.parent);
                false
            });
        parent
    }
}

/// The common run ending at both positions, at most 32.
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

/// Whether a run shared by the ends of two histories means that one was compacted from the
/// other. The start positions can fall below zero.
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
