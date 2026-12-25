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

mod hits;
use hits::*;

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

/// The chain token of `entry` under provider `p`.
fn token(entry: &External<'_>, p: &str) -> String {
    format!("{}/{p}/{}/{}", entry.site.as_str(), entry.access.as_str(), entry.model)
}

fn has_provider(index: Index<'_>, site: Site, p: &str) -> bool {
    match site {
        Site::ModelsDev => index.has_models_dev_provider(p),
        Site::Modelparams => index.has_modelparams_provider(p),
    }
}

/// `compileEntry` for one external chain entry.
fn compile_entry(entry: &External<'_>, hits: &[Hit<'_>], canonical: &Canonical, index: Index<'_>) -> EntryResult {
    let External {
        site,
        provider,
        access,
        model,
    } = *entry;

    // An explicit literal model segment: exact source id, no expansion at all.
    if model != "@id" {
        return literal_entries(entry, canonical, index);
    }

    if provider != "@creator" {
        // An explicit provider: the automatic canonical filter must not overrule it.
        let scoped = original_provider_hits(hits, site, provider, access, canonical, index, false);
        let selection = select_from_hits(&scoped, index);
        let Some(r) = selection.record else {
            return EntryResult::miss(token(entry, provider), selection.reason);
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

    creator_entries(entry, hits, canonical, index)
}

/// The records of a literal model id, under one provider or each of the creator's.
fn literal_entries(entry: &External<'_>, canonical: &Canonical, index: Index<'_>) -> EntryResult {
    let External {
        site,
        provider,
        access,
        model,
    } = *entry;
    let literal = |p: &str, id: &str| -> Option<u32> {
        match site {
            Site::ModelsDev => index.models_dev_record(p, id),
            Site::Modelparams => index.modelparams_record(&format!("{p}|{}", access.as_str()), id),
        }
    };
    if provider == "@creator" {
        let Some(creator) = &canonical.creator else {
            return EntryResult::miss(token(entry, "@creator"), None);
        };
        let compiled: Vec<CompiledEntry> = creator_expansion(creator)
            .iter()
            .filter(|p| site == Site::ModelsDev || has_provider(index, site, p))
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
            return EntryResult::miss(token(entry, "@creator"), None);
        }
        return EntryResult::found(compiled);
    }
    let Some(r) = literal(provider, model) else {
        return EntryResult::miss(token(entry, provider), None);
    };
    let record = index.record(r);
    EntryResult::found(vec![make_entry(
        site,
        access,
        provider,
        record,
        record.canonical_model_id.map(str::to_owned),
        None,
    )])
}

/// `@creator` with `@id`: the caller has checked that the creator is known.
fn creator_entries(entry: &External<'_>, hits: &[Hit<'_>], canonical: &Canonical, index: Index<'_>) -> EntryResult {
    let (site, access) = (entry.site, entry.access);
    let creator = canonical.creator.as_deref().expect("creator checked by the caller");
    let canonical_id = canonical.canonical.as_deref();
    let unified = canonical_id
        .and_then(|id| {
            index
                .canonical_record(id)
                .or_else(|| index.canonical_record(canonical.key.as_deref().unwrap_or("")))
        })
        .map(|r| index.record(r));
    let mut compiled: Vec<CompiledEntry> = Vec::new();
    let mut skip_reason: Option<String> = None;
    for p in creator_expansion(creator)
        .iter()
        .filter(|p| has_provider(index, site, p))
    {
        let scoped = creator_hits(entry, p, hits, canonical, index);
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
        && let (Some(unified), Some(id)) = (unified, canonical_id)
    {
        let literal_provider = canonical_prefix(id);
        if !compiled.iter().any(|e| e.provider == literal_provider) {
            compiled.push(unified_entry(entry, unified, id));
        }
    }
    if compiled.is_empty() {
        return EntryResult::miss(token(entry, "@creator"), skip_reason);
    }
    EntryResult::found(compiled)
}

/// The hits of one of the creator's providers, falling back to the canonical bare id.
fn creator_hits<'h>(
    entry: &External<'_>,
    p: &str,
    hits: &[Hit<'h>],
    canonical: &Canonical,
    index: Index<'h>,
) -> Vec<Hit<'h>> {
    let (site, access) = (entry.site, entry.access);
    let automatic = canonical.ambiguous_reason.is_none();
    let scoped = original_provider_hits(hits, site, p, access, canonical, index, automatic);
    if scoped.is_empty()
        && let Some(bare) = canonical.canonical.as_deref().map(canonical_bare)
    {
        let mut query_ids = vec![bare.to_owned()];
        query_ids.extend(best_level_segments(hits));
        return filter_by_canonical(
            collect_table_hits(index, site, p, access, &query_ids),
            canonical,
            index,
            true,
        );
    }
    scoped
}

/// The logical entry of the unified canonical record `id`.
fn unified_entry(entry: &External<'_>, unified: Record<'_>, id: &str) -> CompiledEntry {
    let (provider, bare) = (canonical_prefix(id), canonical_bare(id));
    CompiledEntry {
        entry: format!("models.dev/{provider}/api_key/{bare}"),
        site: entry.site,
        provider: provider.to_owned(),
        access: entry.access,
        model_id: bare.to_owned(),
        fields: normalize_fields(&unified.fields()),
        canonical: Some(id.to_owned()),
    }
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
        let (chain, override_patches) = apply_rules(root_chain, rules, matched);
        let parsed = expand_chain(
            chain,
            root_chain,
            &format!("models match {} chain", js_quote(public_id)),
        )?;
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
        let conflicts = compile_plan(&mut model, &parsed, hits, &canonical, index, degraded);
        if !conflicts.is_empty() {
            out.errors.push(ModelError {
                error: creator_conflict(public_id, conflicts),
                public_id: model.public_id,
            });
            continue;
        }
        out.models.push(model);
    }
    Ok(out)
}

/// The chain and override patches of a model: each matched rule in order.
fn apply_rules<'c>(
    root_chain: &'c [String],
    rules: &'c [Rule],
    matched: &[usize],
) -> (&'c [String], Vec<Map<String, Value>>) {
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
    (chain, override_patches)
}

/// Fills `model`'s plan from its chain; returns the creators that disagree, if any.
fn compile_plan(
    model: &mut CompiledModel,
    parsed: &[ChainEntry],
    hits: &[Hit<'_>],
    canonical: &Canonical,
    index: Index<'_>,
    degraded: &[Site],
) -> Vec<String> {
    let mut conflicts: Vec<String> = Vec::new();
    for entry in parsed {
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
                conflicts.extend(creators.iter().cloned());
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
        let result = compile_entry(&external, hits, canonical, index);
        model.plan.extend(result.compiled.into_iter().map(PlanNode::External));
        if let Some(miss) = result.unresolved {
            if let Some(reason) = result.skip_reason {
                model.skipped_entries.push((miss.clone(), reason));
            }
            model.unresolved.push(miss);
        }
    }
    conflicts
}

/// The error of a model whose canonical creators disagree.
fn creator_conflict(public_id: &str, conflicts: Vec<String>) -> ChainError {
    let mut unique: Vec<String> = Vec::new();
    for c in conflicts {
        if !unique.contains(&c) {
            unique.push(c);
        }
    }
    chain_error(
        &format!("model {}", js_quote(public_id)),
        format!(
            "ambiguous @creator: canonical creators {} disagree; set an explicit provider in this model's chain",
            unique.join(", ")
        ),
    )
}
