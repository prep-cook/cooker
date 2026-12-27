//! [`Fallback`]: the catalog fallback over registered models, for the client listings
//! (`/v1/models` projections and the Codex client catalog). Owner decisions 2026-11-20:
//!
//! - **Priority.** User `metadata` overrides > the registry row (`@self`) > the external
//!   chain entries, in chain order. The default chain puts `@self` first; a user-written
//!   chain is honoured as written.
//! - **Known versus unknown.** A field whose registry key is present counts as known, even
//!   when its value is 0, false or empty. Only absent keys are filled.
//! - **Thinking.** External data fills only `thinking.levels`, and only when the row has no
//!   `thinking` key at all.
//! - **Membership.** Only models the caller passes in are described; nothing is added.
//! - **Scope.** Request-time reads (model lookup, thinking translation, `default-max-tokens`)
//!   never see filled values.
//!
//! A model's plan is compiled on its first listing and cached for the config snapshot. The
//! bundled snapshot is static data, so nothing is parsed or held at startup.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use ck_config::Config;
use ck_config::metadata::{Metadata, metadata};
use ck_provider::registry::ModelInfo;
use serde_json::{Map, Value};

use super::{CompiledModel, Fields, PlanNode, Rule, bundled, compile};

/// Model id bytes the plan cache holds before it drops the ids the current listing does
/// not ask for. Catalog refreshes replace ids, and real ones total a few hundred KiB at
/// most.
const MAX_CACHED_ID_BYTES: usize = 1 << 20;

/// One listing field, in the registry row's names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Context,
    Output,
    InputModalities,
    OutputModalities,
    Thinking,
}

const SLOTS: [Slot; 5] = [
    Slot::Context,
    Slot::Output,
    Slot::InputModalities,
    Slot::OutputModalities,
    Slot::Thinking,
];

impl Slot {
    /// Registry keys whose presence makes the field known.
    fn known(self) -> &'static [&'static str] {
        match self {
            Slot::Context => &["context_length", "inputTokenLimit"],
            Slot::Output => &["max_completion_tokens", "outputTokenLimit"],
            Slot::InputModalities => &["supportedInputModalities"],
            Slot::OutputModalities => &["supportedOutputModalities"],
            Slot::Thinking => &["thinking"],
        }
    }

    /// The key a filled value is written to: Gemini rows use Gemini's names.
    fn key(self, gemini: bool) -> &'static str {
        match (self, gemini) {
            (Slot::Context, true) => "inputTokenLimit",
            (Slot::Context, false) => "context_length",
            (Slot::Output, true) => "outputTokenLimit",
            (Slot::Output, false) => "max_completion_tokens",
            (Slot::InputModalities, _) => "supportedInputModalities",
            (Slot::OutputModalities, _) => "supportedOutputModalities",
            (Slot::Thinking, _) => "thinking",
        }
    }

    /// The pi fields that supply the slot, in priority order. Gemini's `inputTokenLimit` is
    /// an input limit, so it prefers `max_input_tokens`.
    fn sources(self, gemini: bool) -> &'static [&'static str] {
        match (self, gemini) {
            (Slot::Context, true) => &["max_input_tokens", "context_window"],
            (Slot::Context, false) => &["context_window"],
            (Slot::Output, _) => &["max_output_tokens"],
            (Slot::InputModalities, _) => &["input_modalities"],
            (Slot::OutputModalities, _) => &["output_modalities"],
            (Slot::Thinking, _) => &["supported_reasoning_levels"],
        }
    }

    /// A source value in the registry's shape. Reasoning levels become effort names; an
    /// external source with no level supplies nothing, while an override may set `[]`.
    fn convert(self, value: &Value, from_override: bool) -> Option<Value> {
        if self != Slot::Thinking {
            return Some(value.clone());
        }
        let levels: Vec<Value> = value
            .as_array()?
            .iter()
            .filter_map(|level| level.as_str().or_else(|| level.get("effort")?.as_str()))
            .map(|level| Value::String(level.to_owned()))
            .collect();
        (from_override || !levels.is_empty()).then_some(Value::Array(levels))
    }
}

enum Decision {
    Keep,
    Set(Value),
    Clear,
}

/// One cached plan node: the registry row, or an external entry's fields.
#[derive(Debug)]
enum Node {
    SelfRow,
    External(Fields),
}

/// A model's compiled chain and override patches.
#[derive(Debug, Default)]
struct Plan {
    nodes: Vec<Node>,
    patches: Vec<Map<String, Value>>,
}

impl Plan {
    fn from_model(model: CompiledModel) -> Self {
        let nodes = model
            .plan
            .into_iter()
            .map(|node| match node {
                PlanNode::Record { .. } => Node::SelfRow,
                PlanNode::External(entry) => Node::External(entry.fields),
            })
            .collect();
        Self {
            nodes,
            patches: model.override_patches,
        }
    }

    /// The chain's decision for one slot of `raw`.
    fn chain(&self, slot: Slot, raw: &Map<String, Value>, gemini: bool) -> Decision {
        let known = slot.known().iter().any(|k| raw.contains_key(*k));
        if slot == Slot::Thinking && known {
            return Decision::Keep;
        }
        for node in &self.nodes {
            match node {
                Node::SelfRow if known => return Decision::Keep,
                Node::SelfRow => {}
                Node::External(fields) => {
                    if let Some(value) = slot
                        .sources(gemini)
                        .iter()
                        .find_map(|s| slot.convert(fields.get(*s)?, false))
                    {
                        return Decision::Set(value);
                    }
                }
            }
        }
        Decision::Keep
    }

    /// The overrides' decision for one slot: the patches merged in order (RFC 7396 over
    /// scalar and list fields), then the slot's first set source, else a clear.
    fn overrides(&self, slot: Slot, gemini: bool) -> Option<Decision> {
        let mut cleared = false;
        for source in slot.sources(gemini) {
            match self.patches.iter().rev().find_map(|p| p.get(*source)) {
                Some(Value::Null) => cleared = true,
                Some(value) => return slot.convert(value, true).map(Decision::Set),
                None => {}
            }
        }
        cleared.then_some(Decision::Clear)
    }

    fn edits(&self, info: &ModelInfo) -> impl Iterator<Item = (Slot, Decision, bool)> {
        let gemini = info.kind == "gemini";
        SLOTS.into_iter().map(move |slot| {
            let patch = self.overrides(slot, gemini);
            let replace = patch.is_some() || slot.known().iter().any(|k| info.raw.contains_key(*k));
            (
                slot,
                patch.unwrap_or_else(|| self.chain(slot, &info.raw, gemini)),
                replace,
            )
        })
    }

    /// `raw` with the plan applied.
    fn apply(&self, info: &ModelInfo) -> Map<String, Value> {
        let mut raw = info.raw.clone();
        let gemini = info.kind == "gemini";
        for (slot, decision, _) in self.edits(info) {
            match (decision, slot) {
                (Decision::Keep, _) => {}
                (Decision::Set(levels), Slot::Thinking) => match raw.get_mut("thinking") {
                    Some(Value::Object(thinking)) => {
                        thinking.insert("levels".to_owned(), levels);
                    }
                    _ => {
                        let mut thinking = Map::new();
                        thinking.insert("levels".to_owned(), levels);
                        raw.insert("thinking".to_owned(), Value::Object(thinking));
                    }
                },
                (Decision::Clear, Slot::Thinking) => {
                    if let Some(Value::Object(thinking)) = raw.get_mut("thinking") {
                        thinking.shift_remove("levels");
                    }
                }
                (Decision::Set(value), _) => {
                    for key in slot.known() {
                        if let Some(slot_value) = raw.get_mut(*key) {
                            *slot_value = value.clone();
                        }
                    }
                    raw.insert(slot.key(gemini).to_owned(), value);
                }
                (Decision::Clear, _) => {
                    for key in slot.known() {
                        raw.shift_remove(*key);
                    }
                }
            }
        }
        raw
    }
}

/// A presentation edit keyed by the registry spelling, not an execution capability.
pub struct ListingEdit {
    pub key: &'static str,
    pub value: Option<Value>,
    /// A user override (or a literal chain replacing a known provider value).
    pub replace: bool,
}

/// The catalog fallback of one config snapshot.
#[derive(Debug)]
pub struct Fallback {
    metadata: Arc<Metadata>,
    rules: Vec<Rule>,
    plans: Mutex<HashMap<String, Arc<Plan>>>,
}

/// The config snapshot's fallback; plans compiled for it are dropped with the snapshot.
pub fn fallback(cfg: &Config) -> Arc<Fallback> {
    cfg.derived(|cfg| Fallback::new(metadata(cfg)))
}

impl Fallback {
    pub fn new(metadata: Arc<Metadata>) -> Self {
        let rules = metadata
            .rules
            .iter()
            .map(|rule| Rule {
                chain: rule.chain.clone(),
                overrides: rule.overrides.clone(),
            })
            .collect();
        Self {
            metadata,
            rules,
            plans: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn disabled(&self) -> bool {
        self.metadata.chain.is_empty() && self.metadata.rules.is_empty()
    }

    /// The listing row of one registered model: `info.raw` with unknown fields filled and
    /// the user overrides applied.
    pub fn fill(&self, public_id: &str, info: &ModelInfo) -> Map<String, Value> {
        self.plans(&[public_id]).remove(0).apply(info)
    }

    /// [`Fallback::fill`] for a whole listing, compiling the uncached models together.
    pub fn fill_many(&self, models: &[(&str, &ModelInfo)]) -> Vec<Map<String, Value>> {
        let ids: Vec<&str> = models.iter().map(|(id, _)| *id).collect();
        self.plans(&ids)
            .iter()
            .zip(models)
            .map(|(plan, (_, info))| plan.apply(info))
            .collect()
    }

    /// Changes from the provider's listing row. Preserve existing client-template fields
    /// for fallback additions; config may deliberately replace or clear a known value.
    pub fn listing_edits(&self, models: &[(&str, &ModelInfo)]) -> Vec<Vec<ListingEdit>> {
        let ids: Vec<&str> = models.iter().map(|(id, _)| *id).collect();
        self.plans(&ids)
            .iter()
            .zip(models)
            .map(|(plan, (_, info))| {
                plan.edits(info)
                    .filter_map(|(slot, decision, replace)| {
                        let value = match decision {
                            Decision::Keep => return None,
                            Decision::Set(value) => Some(value),
                            Decision::Clear => None,
                        };
                        Some(ListingEdit {
                            key: slot.key(info.kind == "gemini"),
                            value,
                            replace,
                        })
                    })
                    .collect()
            })
            .collect()
    }

    fn plans(&self, ids: &[&str]) -> Vec<Arc<Plan>> {
        let mut plans = self.plans.lock().unwrap_or_else(PoisonError::into_inner);
        let mut seen = HashSet::new();
        let missing: Vec<&str> = ids
            .iter()
            .copied()
            .filter(|id| !plans.contains_key(*id) && seen.insert(*id))
            .collect();
        if !missing.is_empty() {
            let cached: usize = plans.keys().map(String::len).sum();
            if cached + missing.iter().map(|id| id.len()).sum::<usize>() > MAX_CACHED_ID_BYTES {
                let wanted: HashSet<&str> = ids.iter().copied().collect();
                plans.retain(|id, _| wanted.contains(id.as_str()));
            }
            let matches: Vec<Vec<usize>> = missing.iter().map(|id| self.metadata.matching(id)).collect();
            match compile(
                &self.metadata.chain,
                &self.rules,
                &missing,
                &matches,
                bundled::index(),
                &[],
            ) {
                Ok(compiled) => {
                    for model in compiled.models {
                        plans.insert(model.public_id.clone(), Arc::new(Plan::from_model(model)));
                    }
                    for error in compiled.errors {
                        tracing::warn!(model = %error.public_id, "catalog fallback skipped: {}", error.error);
                    }
                }
                Err(error) => tracing::warn!("catalog fallback skipped: {error}"),
            }
            // A model the compiler refused still takes its overrides.
            for (id, matched) in missing.iter().zip(&matches) {
                plans.entry((*id).to_owned()).or_insert_with(|| {
                    Arc::new(Plan {
                        nodes: Vec::new(),
                        patches: matched
                            .iter()
                            .filter_map(|&i| self.rules[i].overrides.clone())
                            .collect(),
                    })
                });
            }
        }
        ids.iter().map(|id| plans[*id].clone()).collect()
    }
}

#[cfg(test)]
#[path = "fallback_tests.rs"]
mod tests;
