//! The compiler: per public id, the internal query, canonical identity and the chain plan
//! (`collectHits`, `resolveCanonical`, `selectFromHits`, `compileEntry`, `compileCatalog`;
//! model-metadata.ts:283-460, 913-1509).

use std::collections::HashMap;

use serde_json::{Map, Value};

use super::index::{Hit, HitAccess, Index, Record, SEG_CANONICAL, SEG_MODELPARAMS, SEG_MODELS_DEV, skeleton};
use super::{
    Access, ChainEntry, ChainError, Fields, QueryPattern, Site, chain_error, expand_chain, field_is_missing, js_quote,
    normalize_fields, query_segment, strip_date,
};

/// One ordered metadata rule (`ModelRule`); the host matches its glob.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rule {
    /// Raw chain tokens; may contain `@default`.
    pub chain: Option<Vec<String>>,
    pub overrides: Option<Map<String, Value>>,
}

/// `CompiledEntry`: one concrete external source record of a model's plan.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledEntry {
    /// `site/provider/access/model`.
    pub entry: String,
    pub site: Site,
    pub provider: String,
    pub access: Access,
    pub model_id: String,
    pub fields: Fields,
    pub canonical: Option<String>,
}

/// `CompiledPlanNode`.
#[derive(Clone, Debug, PartialEq)]
pub enum PlanNode {
    External(CompiledEntry),
    Record { keyword: String },
}

/// `CompiledModel`, without the inspection-only candidate list.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledModel {
    pub public_id: String,
    /// 1-based indexes of the matched rules.
    pub matched_rules: Vec<usize>,
    pub plan: Vec<PlanNode>,
    /// Chain entries that resolved to no record.
    pub unresolved: Vec<String>,
    /// False when the effective chain has no external entry.
    pub external_chain: bool,
    pub canonical: Option<String>,
    /// (entry, reason) of entries skipped for ambiguity.
    pub skipped_entries: Vec<(String, String)>,
    pub override_patches: Vec<Map<String, Value>>,
}

/// A model the extension's compiler would reject with `MetadataConfigError` (ambiguous
/// `@creator`). The host keeps compiling the other models.
#[derive(Clone, Debug, PartialEq)]
pub struct ModelError {
    pub public_id: String,
    pub error: ChainError,
}

/// `CompiledCatalog`, without the inspection-only parts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Compiled {
    pub models: Vec<CompiledModel>,
    pub errors: Vec<ModelError>,
}

/// `CREATOR_ALIAS_GROUPS`.
pub const CREATOR_ALIAS_GROUPS: [&[&str]; 3] = [
    &["zhipuai", "zai", "z-ai"],
    &["moonshotai", "moonshot"],
    &["thinkingmachines", "thinking-machines"],
];

fn canonical_creator(prefix: &str) -> &str {
    CREATOR_ALIAS_GROUPS
        .iter()
        .find(|g| g.contains(&prefix))
        .map_or(prefix, |g| g[0])
}

fn creator_expansion(creator: &str) -> Vec<String> {
    CREATOR_ALIAS_GROUPS.iter().find(|g| g[0] == creator).map_or_else(
        || vec![creator.to_owned()],
        |g| g.iter().map(|s| (*s).to_owned()).collect(),
    )
}

/// `normalizeCanonical`.
fn normalize_canonical(canonical: &str) -> Option<String> {
    let slash = canonical.find('/').filter(|s| *s > 0)?;
    Some(format!(
        "{}{}",
        canonical_creator(&canonical[..slash]),
        &canonical[slash..]
    ))
}

fn canonical_bare(canonical: &str) -> &str {
    canonical.find('/').map_or(canonical, |s| &canonical[s + 1..])
}

fn canonical_prefix(canonical: &str) -> &str {
    canonical.find('/').map_or("", |s| &canonical[..s])
}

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
fn collect_hits<'a>(index: Index<'a>, indexes: &[usize], segment: &str) -> Vec<Hit<'a>> {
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
fn collect_table_hits<'a>(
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
struct Canonical {
    canonical: Option<String>,
    key: Option<String>,
    creator: Option<String>,
    conflicting_creators: Option<Vec<String>>,
    ambiguous_reason: Option<String>,
}

/// `resolveCanonical`.
fn resolve_canonical(hits: &[Hit<'_>]) -> Canonical {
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
struct Selection {
    record: Option<u32>,
    reason: Option<String>,
}

/// `selectFromHits`: only the highest level counts; same-level hits must collapse to one
/// canonical group with consistent capability fields.
fn select_from_hits(hits: &[Hit<'_>], index: Index<'_>) -> Selection {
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
fn best_level_segments(hits: &[Hit<'_>]) -> Vec<String> {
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
fn make_entry(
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
fn filter_by_canonical<'a>(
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
fn original_provider_hits<'a>(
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

struct EntryResult {
    compiled: Vec<CompiledEntry>,
    unresolved: Option<String>,
    skip_reason: Option<String>,
}

impl EntryResult {
    fn miss(token: String, skip_reason: Option<String>) -> Self {
        Self {
            compiled: Vec::new(),
            unresolved: Some(token),
            skip_reason,
        }
    }

    fn found(compiled: Vec<CompiledEntry>) -> Self {
        Self {
            compiled,
            unresolved: None,
            skip_reason: None,
        }
    }
}

/// One external chain entry, as `compileEntry` reads it.
struct External<'e> {
    site: Site,
    provider: &'e str,
    access: Access,
    model: &'e str,
}

/// `compileEntry` for one external chain entry.
fn compile_entry(entry: &External<'_>, hits: &[Hit<'_>], canonical: &Canonical, index: Index<'_>) -> EntryResult {
    let External {
        site,
        provider,
        access,
        model,
    } = *entry;
    let token = |p: &str| format!("{}/{p}/{}/{model}", site.as_str(), access.as_str());
    let modelparams_key = |p: &str| format!("{p}|{}", access.as_str());
    let literal = |p: &str, id: &str| -> Option<u32> {
        match site {
            Site::ModelsDev => index.models_dev_record(p, id),
            Site::Modelparams => index.modelparams_record(&modelparams_key(p), id),
        }
    };
    let has_provider = |p: &str| match site {
        Site::ModelsDev => index.has_models_dev_provider(p),
        Site::Modelparams => index.has_modelparams_provider(p),
    };

    // An explicit literal model segment: exact source id, no expansion at all.
    if model != "@id" {
        if provider == "@creator" {
            let Some(creator) = &canonical.creator else {
                return EntryResult::miss(token("@creator"), None);
            };
            let compiled: Vec<CompiledEntry> = creator_expansion(creator)
                .iter()
                .filter(|p| site == Site::ModelsDev || has_provider(p))
                .filter_map(|p| {
                    literal(p, model).map(|r| {
                        let record = index.record(r);
                        make_entry(
                            site,
                            access,
                            p,
                            record,
                            record.canonical_model_id.map(str::to_owned),
                            None,
                        )
                    })
                })
                .collect();
            if compiled.is_empty() {
                return EntryResult::miss(token("@creator"), None);
            }
            return EntryResult::found(compiled);
        }
        let Some(r) = literal(provider, model) else {
            return EntryResult::miss(token(provider), None);
        };
        let record = index.record(r);
        return EntryResult::found(vec![make_entry(
            site,
            access,
            provider,
            record,
            record.canonical_model_id.map(str::to_owned),
            None,
        )]);
    }

    if provider != "@creator" {
        // An explicit provider: the automatic canonical filter must not overrule it.
        let scoped = original_provider_hits(hits, site, provider, access, canonical, index, false);
        let selection = select_from_hits(&scoped, index);
        let Some(r) = selection.record else {
            return EntryResult::miss(token(provider), selection.reason);
        };
        let record = index.record(r);
        return EntryResult::found(vec![make_entry(
            site,
            access,
            provider,
            record,
            record.canonical_model_id.map(str::to_owned),
            None,
        )]);
    }

    // `@creator` with `@id`: the caller has checked that the creator is known.
    let creator = canonical.creator.as_deref().expect("creator checked by the caller");
    let canonical_id = canonical.canonical.as_deref();
    let canonical_bare_id = canonical_id.map(canonical_bare);
    let unified = canonical_id
        .and_then(|id| {
            index
                .canonical_record(id)
                .or_else(|| index.canonical_record(canonical.key.as_deref().unwrap_or("")))
        })
        .map(|r| index.record(r));
    let automatic = canonical.ambiguous_reason.is_none();
    let mut compiled: Vec<CompiledEntry> = Vec::new();
    let mut skip_reason: Option<String> = None;
    for p in creator_expansion(creator).iter().filter(|p| has_provider(p)) {
        let mut scoped = original_provider_hits(hits, site, p, access, canonical, index, automatic);
        if scoped.is_empty()
            && let Some(bare) = canonical_bare_id
        {
            let mut query_ids = vec![bare.to_owned()];
            query_ids.extend(best_level_segments(hits));
            scoped = filter_by_canonical(
                collect_table_hits(index, site, p, access, &query_ids),
                canonical,
                index,
                true,
            );
        }
        let selection = select_from_hits(&scoped, index);
        if let Some(r) = selection.record {
            let record = index.record(r);
            let declared = record.canonical_model_id.or(canonical_id).map(str::to_owned);
            let fill = if site == Site::ModelsDev { unified } else { None };
            compiled.push(make_entry(site, access, p, record, declared, fill));
        } else if let Some(reason) = selection.reason {
            skip_reason = Some(format!("{p}: {reason}"));
        }
    }
    // Unified canonical data forms a logical entry when the canonical provider itself has
    // no concrete record (automatic api_key only).
    if site == Site::ModelsDev
        && access == Access::ApiKey
        && let (Some(unified), Some(id), Some(bare)) = (unified, canonical_id, canonical_bare_id)
    {
        let literal_provider = canonical_prefix(id);
        if !compiled.iter().any(|e| e.provider == literal_provider) {
            compiled.push(CompiledEntry {
                entry: format!("models.dev/{literal_provider}/api_key/{bare}"),
                site,
                provider: literal_provider.to_owned(),
                access,
                model_id: bare.to_owned(),
                fields: normalize_fields(&unified.fields()),
                canonical: Some(id.to_owned()),
            });
        }
    }
    if compiled.is_empty() {
        return EntryResult::miss(token("@creator"), skip_reason);
    }
    EntryResult::found(compiled)
}

/// `compileCatalog`. `rule_matches[i]` holds the 0-based indexes of the rules whose glob
/// matches `public_ids[i]`, in rule order; `degraded` sites resolve no external entry.
/// Chain syntax errors fail the whole compile; an ambiguous `@creator` fails only its model.
pub fn compile(
    root_chain: &[String],
    rules: &[Rule],
    public_ids: &[&str],
    rule_matches: &[Vec<usize>],
    index: Index<'_>,
    degraded: &[Site],
) -> Result<Compiled, ChainError> {
    if !rules.is_empty() && rule_matches.len() != public_ids.len() {
        return Err(chain_error(
            "compile",
            "rule matches must be computed on the host for every public id",
        ));
    }
    let mut out = Compiled::default();
    let mut query_cache: HashMap<String, Vec<Hit<'_>>> = HashMap::new();
    for (position, public_id) in public_ids.iter().enumerate() {
        let matched: &[usize] = rule_matches.get(position).map_or(&[], Vec::as_slice);
        let mut chain: &[String] = root_chain;
        let mut override_patches = Vec::new();
        for &i in matched {
            let rule = &rules[i];
            if let Some(c) = &rule.chain {
                chain = c;
            }
            if let Some(o) = &rule.overrides {
                override_patches.push(o.clone());
            }
        }
        let parsed = expand_chain(
            chain,
            root_chain,
            &format!("models match {} chain", js_quote(public_id)),
        )?;
        let uses_creator = parsed
            .iter()
            .any(|e| matches!(e, ChainEntry::External { provider, .. } if provider == "@creator"));
        let external_chain = parsed.iter().any(|e| matches!(e, ChainEntry::External { .. }));
        let segment = query_segment(public_id);
        // A chain without external entries never reads the tables.
        let hits: &[Hit<'_>] = if external_chain {
            query_cache
                .entry(segment.to_owned())
                .or_insert_with(|| collect_hits(index, &[SEG_MODELS_DEV, SEG_CANONICAL, SEG_MODELPARAMS], segment))
        } else {
            &[]
        };
        let canonical = resolve_canonical(hits);
        let mut model = CompiledModel {
            public_id: (*public_id).to_owned(),
            matched_rules: matched.iter().map(|i| i + 1).collect(),
            plan: Vec::new(),
            unresolved: Vec::new(),
            external_chain,
            canonical: canonical.canonical.clone(),
            skipped_entries: Vec::new(),
            override_patches,
        };
        let mut conflicts: Vec<String> = Vec::new();
        for entry in &parsed {
            let external = match entry {
                ChainEntry::Record { keyword } => {
                    model.plan.push(PlanNode::Record {
                        keyword: keyword.clone(),
                    });
                    continue;
                }
                ChainEntry::External {
                    site,
                    provider,
                    access,
                    model,
                } => External {
                    site: *site,
                    provider,
                    access: *access,
                    model,
                },
            };
            let (site, access) = (external.site, external.access);
            if degraded.contains(&site) {
                model.unresolved.push(format!(
                    "{}/{}/{}/{}",
                    site.as_str(),
                    external.provider,
                    access.as_str(),
                    external.model
                ));
                continue;
            }
            if external.provider == "@creator" {
                if let Some(creators) = &canonical.conflicting_creators {
                    if uses_creator {
                        conflicts.extend(creators.iter().cloned());
                    }
                    continue;
                }
                let token = format!("{}/@creator/{}/@id", site.as_str(), access.as_str());
                if let Some(reason) = &canonical.ambiguous_reason {
                    model.skipped_entries.push((token.clone(), reason.clone()));
                }
                if canonical.creator.is_none() {
                    model.unresolved.push(token);
                    continue;
                }
            }
            let result = compile_entry(&external, hits, &canonical, index);
            model.plan.extend(result.compiled.into_iter().map(PlanNode::External));
            if let Some(miss) = result.unresolved {
                if let Some(reason) = result.skip_reason {
                    model.skipped_entries.push((miss.clone(), reason));
                }
                model.unresolved.push(miss);
            }
        }
        if !conflicts.is_empty() {
            let mut unique: Vec<String> = Vec::new();
            for c in conflicts {
                if !unique.contains(&c) {
                    unique.push(c);
                }
            }
            out.errors.push(ModelError {
                public_id: model.public_id,
                error: chain_error(
                    &format!("model {}", js_quote(public_id)),
                    format!(
                        "ambiguous @creator: canonical creators {} disagree; set an explicit provider in this model's chain",
                        unique.join(", ")
                    ),
                ),
            });
            continue;
        }
        out.models.push(model);
    }
    Ok(out)
}
