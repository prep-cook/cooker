//! The index hits of one entry: collecting them and resolving what they name.

use super::*;

/// Hits deduped by identity keeping the best level, in first-seen order (a JavaScript
/// `Map` keeps a key's first position when it is set again).
#[derive(Default)]
struct HitSet<'a> {
    hits: Vec<Hit<'a>>,
    slot: HashMap<String, usize>,
}

impl<'a> HitSet<'a> {
    fn offer(&mut self, hit: Hit<'a>) {
        let key = hit.identity();
        match self.slot.get(&key) {
            Some(&i) => {
                if hit.level < self.hits[i].level {
                    self.hits[i] = hit;
                }
            }
            None => {
                self.slot.insert(key, self.hits.len());
                self.hits.push(hit);
            }
        }
    }
}

/// `collectHits`. The separator/case pass reads only the segments that share the query's
/// skeleton, in insertion order: exactly the keys the extension's full scan can match.
pub(super) fn collect_hits<'a>(index: Index<'a>, indexes: &[usize], segment: &str) -> Vec<Hit<'a>> {
    let mut all: Vec<Hit<'a>> = Vec::new();
    let pattern = QueryPattern::new(segment);
    let stripped = strip_date(segment);
    let stripped_pattern = stripped.and_then(QueryPattern::new);
    for &i in indexes {
        all.extend(index.get(i, segment, 0));
        if let Some(pattern) = &pattern {
            for (key, seg) in index.same_skeleton(i, &skeleton(segment)) {
                if key != segment && pattern.matches(key) {
                    all.extend(index.seg_level_hits(seg, 1));
                }
            }
        }
        if let Some(stripped) = stripped {
            all.extend(index.get(i, stripped, 2));
            if let Some(pattern) = &stripped_pattern {
                for (key, seg) in index.same_skeleton(i, &skeleton(stripped)) {
                    if key != stripped && key != segment && pattern.matches(key) {
                        all.extend(index.seg_level_hits(seg, 2));
                    }
                }
            }
        }
    }
    let mut set = HitSet::default();
    all.into_iter().for_each(|h| set.offer(h));
    set.hits
}

/// `collectTableHits` over one provider table (`models.dev|<p>` or
/// `modelparams.dev|<p>|<access>`): the site index's hits of that table. Hit order may
/// differ from a per-table index, but selection never depends on it (groups are judged by
/// count, members by sorted source id).
pub(super) fn collect_table_hits<'a>(
    index: Index<'a>,
    site: Site,
    provider: &str,
    access: Access,
    query_ids: &[String],
) -> Vec<Hit<'a>> {
    let site_index = if site == Site::ModelsDev {
        SEG_MODELS_DEV
    } else {
        SEG_MODELPARAMS
    };
    let mut set = HitSet::default();
    for query in query_ids {
        collect_hits(index, &[site_index], query)
            .into_iter()
            .filter(|h| h.provider == provider && (site == Site::ModelsDev || h.access == HitAccess::Typed(access)))
            .for_each(|h| set.offer(h));
    }
    set.hits
}

/// `CanonicalResolution`.
#[derive(Debug, Default)]
pub(super) struct Canonical {
    pub(super) canonical: Option<String>,
    pub(super) key: Option<String>,
    pub(super) creator: Option<String>,
    pub(super) conflicting_creators: Option<Vec<String>>,
    pub(super) ambiguous_reason: Option<String>,
}

/// `resolveCanonical`.
pub(super) fn resolve_canonical(hits: &[Hit<'_>]) -> Canonical {
    let identity: Vec<&Hit<'_>> = hits
        .iter()
        .filter(|h| h.canonical.is_some_and(|c| !c.is_empty()))
        .collect();
    let Some(best) = identity.iter().map(|h| h.level).min() else {
        return Canonical::default();
    };
    let at_best: Vec<&Hit<'_>> = identity.iter().copied().filter(|h| h.level == best).collect();
    let direct: Vec<&Hit<'_>> = at_best.iter().copied().filter(|h| h.unified).collect();
    let pool = if direct.is_empty() { at_best } else { direct };
    // Normalized key -> literal, insertion ordered.
    let mut normalized: Vec<(String, String)> = Vec::new();
    for hit in pool {
        let literal = hit.canonical.expect("filtered above").to_owned();
        let Some(key) = normalize_canonical(&literal) else {
            continue;
        };
        let head = canonical_prefix(&key).to_owned();
        match normalized.iter_mut().find(|(k, _)| *k == key) {
            None => normalized.push((key, literal)),
            Some((_, prev)) => {
                let literal_is_head = canonical_prefix(&literal) == head;
                let prev_is_head = canonical_prefix(prev) == head;
                if (literal_is_head && !prev_is_head) || (literal_is_head == prev_is_head && literal < *prev) {
                    *prev = literal;
                }
            }
        }
    }
    let mut creators: Vec<String> = Vec::new();
    for (key, _) in &normalized {
        let creator = canonical_prefix(key).to_owned();
        if !creators.contains(&creator) {
            creators.push(creator);
        }
    }
    if creators.len() > 1 {
        creators.sort();
        return Canonical {
            conflicting_creators: Some(creators),
            ..Canonical::default()
        };
    }
    if normalized.len() > 1 {
        let mut ids: Vec<&str> = normalized.iter().map(|(_, l)| l.as_str()).collect();
        ids.sort();
        return Canonical {
            creator: creators.into_iter().next(),
            ambiguous_reason: Some(format!(
                "multiple canonical models {} at match level {best}",
                ids.join(", ")
            )),
            ..Canonical::default()
        };
    }
    match normalized.into_iter().next() {
        None => Canonical::default(),
        Some((key, literal)) => Canonical {
            creator: Some(canonical_prefix(&key).to_owned()),
            canonical: Some(literal),
            key: Some(key),
            ..Canonical::default()
        },
    }
}

/// `TableSelection`.
pub(super) struct Selection {
    pub(super) record: Option<u32>,
    pub(super) reason: Option<String>,
}

/// `selectFromHits`: only the highest level counts; same-level hits must collapse to one
/// canonical group with consistent capability fields.
pub(super) fn select_from_hits(hits: &[Hit<'_>], index: Index<'_>) -> Selection {
    let Some(level) = hits.iter().map(|h| h.level).min() else {
        return Selection {
            record: None,
            reason: None,
        };
    };
    let at_best: Vec<&Hit<'_>> = hits.iter().filter(|h| h.level == level).collect();
    let mut groups: Vec<(String, Vec<&Hit<'_>>)> = Vec::new();
    for hit in &at_best {
        let physical = format!("?|{}", hit.physical_key());
        let key = index
            .record(hit.record)
            .canonical_model_id
            .and_then(normalize_canonical)
            .unwrap_or(physical);
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => g.push(hit),
            None => groups.push((key, vec![hit])),
        }
    }
    if groups.len() > 1 {
        let mut ids: Vec<&str> = at_best.iter().map(|h| h.source_id).collect();
        ids.sort();
        return Selection {
            record: None,
            reason: Some(format!(
                "multiple canonical identities at the same match level ({})",
                ids.join(", ")
            )),
        };
    }
    let mut group = groups.pop().expect("at least one hit").1;
    group.sort_by(|a, b| a.source_id.cmp(b.source_id));
    let first = group[0];
    let signature = index.record(first.record).capability_signature();
    if group
        .iter()
        .any(|h| index.record(h.record).capability_signature() != signature)
    {
        let ids: Vec<&str> = group.iter().map(|h| h.source_id).collect();
        return Selection {
            record: None,
            reason: Some(format!("conflicting same-level aliases ({})", ids.join(", "))),
        };
    }
    Selection {
        record: Some(first.record),
        reason: None,
    }
}

/// `bestLevelSegments`.
pub(super) fn best_level_segments(hits: &[Hit<'_>]) -> Vec<String> {
    let Some(level) = hits.iter().map(|h| h.level).min() else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for hit in hits.iter().filter(|h| h.level == level) {
        let segment = query_segment(hit.source_id).to_owned();
        if !out.contains(&segment) {
            out.push(segment);
        }
    }
    out
}

/// `makeEntry`: provider fields, gaps filled from unified canonical data on the api_key path.
pub(super) fn make_entry(
    site: Site,
    access: Access,
    provider: &str,
    record: Record<'_>,
    canonical: Option<String>,
    unified: Option<Record<'_>>,
) -> CompiledEntry {
    let mut fields = normalize_fields(&record.fields());
    if access == Access::ApiKey
        && let Some(unified) = unified
    {
        for (key, value) in normalize_fields(&unified.fields()) {
            if field_is_missing(&key, fields.get(&key)) {
                fields.insert(key, value);
            }
        }
    }
    CompiledEntry {
        entry: format!("{}/{provider}/{}/{}", site.as_str(), access.as_str(), record.model_id),
        site,
        provider: provider.to_owned(),
        access,
        model_id: record.model_id.to_owned(),
        fields,
        canonical,
    }
}

/// `filterByCanonical`: the automatic `@creator` constraint.
pub(super) fn filter_by_canonical<'a>(
    hits: Vec<Hit<'a>>,
    canonical: &Canonical,
    index: Index<'_>,
    automatic: bool,
) -> Vec<Hit<'a>> {
    let Some(key) = canonical.key.as_deref().filter(|_| automatic) else {
        return hits;
    };
    hits.into_iter()
        .filter(|h| match index.record(h.record).canonical_model_id {
            None => true,
            Some(declared) => normalize_canonical(declared).as_deref() == Some(key),
        })
        .collect()
}

/// `originalProviderHits`.
pub(super) fn original_provider_hits<'a>(
    hits: &[Hit<'a>],
    site: Site,
    provider: &str,
    access: Access,
    canonical: &Canonical,
    index: Index<'_>,
    automatic: bool,
) -> Vec<Hit<'a>> {
    let scoped: Vec<Hit<'a>> = hits
        .iter()
        .filter(|h| {
            !h.unified
                && h.site == site
                && h.provider == provider
                && (site == Site::ModelsDev || h.access == HitAccess::Typed(access))
        })
        .cloned()
        .collect();
    filter_by_canonical(scoped, canonical, index, automatic)
}
