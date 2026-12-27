//! Virtual router definitions and request-local model decisions, not provider registrations.

mod benchmarks;
mod ranking;
pub(crate) use benchmarks::{BenchmarkUpdater, Catalog as BenchmarkCatalog};
#[cfg(test)]
pub(crate) use benchmarks::{Generation, finish_round};
pub(crate) use ranking::TOP_DIFFICULTY;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ck_config::routing::{Routing, parse_providers};
use ck_config::{Config, gostr::GoStr};
use ck_provider::registry::dynamic::{Registry, Spec, Suspension};
use serde_yaml_ng::Value;

use ranking::{Variant, cheaper, cheapest, effort, effort_shift, heuristic, requirement, split_suffix, variants};
pub(crate) use ranking::{Variant as Rated, estimate_tokens, fresh_turn, last_user_text};

pub(crate) struct Settings {
    routers: Vec<Router>,
    pub(super) listed: Vec<Spec>,
}

pub(crate) struct Router {
    pub(crate) name: String,
    tier: Tier,
    pub(crate) judge: String,
    pub(crate) entries: Vec<Entry>,
    pub(crate) routing: Arc<Routing>,
    fallback_models: usize,
}

pub(crate) struct Entry {
    pub(crate) model: String,
    aa: String,
    price: Option<f64>,
}

#[derive(Clone, Copy)]
enum Tier {
    Cost,
    Balanced,
    Quality,
}

impl Tier {
    fn shift(self) -> f64 {
        match self {
            Self::Cost => -0.15,
            Self::Balanced => 0.0,
            Self::Quality => 0.2,
        }
    }
}

pub(crate) fn settings(config: &Config) -> Arc<Settings> {
    config.derived(parse)
}

impl Settings {
    pub(crate) fn router<'s, 'm>(&'s self, model: &'m str) -> Option<(&'s Router, Option<&'m str>)> {
        let (base, suffix) = split_suffix(model);
        let at = self.listed.iter().position(|spec| spec.id == base.trim())?;
        Some((&self.routers[at], suffix.map(str::trim).filter(|s| !s.is_empty())))
    }

    pub(crate) fn routers(&self) -> &[Router] {
        &self.routers
    }

    pub(crate) fn targets<'a>(
        &'a self,
        router: &'a Router,
        registry: &'a Registry,
    ) -> impl Iterator<Item = (&'a str, Option<&'a Entry>)> {
        let configured = router.entries.iter().map(|entry| (entry.model.as_str(), Some(entry)));
        let implicit = router
            .entries
            .is_empty()
            .then(|| registry.available_with(|_, _| Suspension::None))
            .into_iter()
            .flatten()
            .map(|spec| (spec.id.as_str(), None));
        configured
            .chain(implicit)
            .filter(|(model, _)| self.router(model).is_none())
    }
}

pub(crate) fn measured(model: &str, entry: Option<&Entry>, spec: &Spec, catalog: &BenchmarkCatalog) -> Vec<Variant> {
    let (base, _) = split_suffix(model);
    variants(spec, entry, catalog)
        .into_iter()
        .map(|mut variant| {
            let (_, suffix) = split_suffix(&variant.pattern);
            variant.pattern = with_suffix(base, suffix);
            variant.model = base.to_owned();
            variant
        })
        .collect()
}

fn text(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        ck_config::go_string(value).trim().to_owned()
    }
}

fn parse(config: &Config) -> Settings {
    let mut routers = Vec::new();
    let mut listed: Vec<Spec> = Vec::new();
    for raw in config.document["model-routers"].as_sequence().into_iter().flatten() {
        let name = text(&raw["name"]);
        if name.is_empty() || name == "auto" || listed.iter().any(|spec| spec.id == name) {
            tracing::warn!("model-routers: skipping an entry without a usable, unique name");
            continue;
        }
        let judge = raw["judge"].as_str().map(str::trim).unwrap_or_default();
        if judge.is_empty() {
            tracing::warn!("model-routers: {name}: skipped, a router needs a judge model");
            continue;
        }
        listed.push(Spec {
            id: name.clone(),
            object: "model".into(),
            owned_by: "cooker".into(),
            display_name: name.clone(),
            ..Default::default()
        });
        routers.push(parse_router(config, raw, &name, judge));
    }
    Settings { routers, listed }
}

fn parse_router(config: &Config, raw: &Value, name: &str, judge: &str) -> Router {
    let tier = match text(&raw["tier"]).go_lower().as_str() {
        "cost" => Tier::Cost,
        "quality" => Tier::Quality,
        "" | "balanced" => Tier::Balanced,
        other => {
            tracing::warn!("model-routers: {name}: unknown tier {other:?}, using balanced");
            Tier::Balanced
        }
    };
    let entries = raw["models"]
        .as_sequence()
        .into_iter()
        .flatten()
        .filter_map(|value| {
            let (model, aa, price) = if value.is_mapping() {
                let price = value["price"]["input"].as_f64().zip(value["price"]["output"].as_f64());
                (
                    text(&value["model"]),
                    text(&value["aa"]),
                    price.map(|(input, output)| benchmarks::blend(input, output)),
                )
            } else {
                (text(value), String::new(), None)
            };
            (!model.is_empty()).then_some(Entry { model, aa, price })
        })
        .collect();
    let mut routing = config.routing().clone();
    let (exclude, order, _) = parse_providers(&raw["providers"]);
    routing.providers.exclude.extend(exclude);
    if !order.is_empty() {
        routing.providers.order = order;
    }
    Router {
        name: name.to_owned(),
        tier,
        judge: judge.to_owned(),
        entries,
        routing: Arc::new(routing),
        fallback_models: raw["fallback-models"].as_u64().unwrap_or(0) as usize,
    }
}

pub(crate) type BindingKey = (String, String, String);

#[derive(Default)]
pub(crate) struct Affinity(Mutex<HashMap<BindingKey, (Variant, Instant)>>);

const STICKY_TTL: Duration = Duration::from_secs(3600);
const STICKY_MAX: usize = 65536;

impl Affinity {
    pub(crate) fn bound(&self, key: &BindingKey, now: Instant, refresh: bool) -> Option<Rated> {
        let mut bindings = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (bound, expiry) = bindings.get_mut(key).filter(|(_, expiry)| *expiry > now)?;
        if refresh {
            *expiry = now + STICKY_TTL;
        }
        Some(bound.clone())
    }

    pub(crate) fn commit(&self, key: BindingKey, bound: Rated, now: Instant) {
        let mut bindings = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if bindings.len() >= STICKY_MAX {
            bindings.retain(|_, (_, expiry)| *expiry > now);
            // ponytail: a full table of live conversations starts over; LRU if that happens.
            if bindings.len() >= STICKY_MAX {
                bindings.clear();
            }
        }
        bindings.insert(key, (bound, now + STICKY_TTL));
    }
}

pub(crate) struct Decision {
    pub(crate) model: String,
    pub(crate) rated: Option<Rated>,
    left: usize,
    pub(crate) need: Option<f64>,
    tried: Vec<String>,
}

impl Decision {
    pub(crate) fn choosing_bound(router: &Router, bound: Rated, need: Option<f64>, suffix: Option<&str>) -> Self {
        Self {
            model: preferred_suffix(&bound.pattern, suffix),
            need,
            tried: vec![bound.model.clone()],
            left: router.fallback_models,
            rated: Some(bound),
        }
    }

    pub(crate) fn choose(
        router: &Router,
        pool: &[Variant],
        unrated: Option<&str>,
        body: &[u8],
        tokens: usize,
        suffix: Option<&str>,
        grade: Option<f64>,
    ) -> Option<Self> {
        let difficulty = (grade.unwrap_or_else(|| heuristic(body, tokens)) + effort_shift(&effort(suffix, body)))
            .clamp(0.0, ranking::TOP_DIFFICULTY);
        let need = requirement(pool, difficulty, router.tier);
        let rated = need.and_then(|need| cheapest(pool, need));
        let model = rated.map(|pick| pick.pattern.as_str()).or(unrated)?;
        Some(Self {
            model: preferred_suffix(model, suffix),
            rated: rated.cloned(),
            left: router.fallback_models,
            need,
            tried: vec![split_suffix(model).0.to_owned()],
        })
    }

    pub(crate) fn advance(&mut self, pool: &[Variant], candidates: &[String], suffix: Option<&str>) -> bool {
        if self.left == 0 {
            return false;
        }
        let available = |model: &str| !self.tried.iter().any(|m| m.go_eq_fold(split_suffix(model).0));
        let rated = || pool.iter().filter(|v| available(&v.model));
        let pick = self.need.and_then(|need| {
            rated()
                .filter(|v| v.index >= need)
                .min_by(cheaper)
                .or_else(|| rated().max_by(|a, b| a.index.total_cmp(&b.index)))
        });
        let selected = pick
            .map(|v| v.pattern.as_str())
            .or_else(|| candidates.iter().map(String::as_str).find(|m| available(m)));
        let Some(model) = selected else {
            return false;
        };
        self.left -= 1;
        self.tried.push(split_suffix(model).0.to_owned());
        self.model = preferred_suffix(model, suffix);
        self.rated = pick.cloned();
        true
    }
}

pub(crate) fn split(model: &str) -> (&str, Option<&str>) {
    split_suffix(model)
}

pub(crate) fn with_suffix(model: &str, suffix: Option<&str>) -> String {
    suffix.map_or_else(|| model.to_owned(), |level| format!("{model}({level})"))
}

fn preferred_suffix(model: &str, suffix: Option<&str>) -> String {
    with_suffix(model, suffix.filter(|_| split_suffix(model).1.is_none()))
}
