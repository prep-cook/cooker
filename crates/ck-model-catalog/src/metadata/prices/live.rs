use std::collections::{HashMap, HashSet, hash_map::Entry};

use ck_config::model_prices::{MAX_RATE, Rates, decimal};
use serde_json::Value;

use super::{at_model, direct, query_segment};

type Tiers = Vec<(u64, Rates)>;
type Records = HashMap<String, HashMap<String, usize>>;

/// The price rows and identities needed for lookups, without the source document.
#[derive(Debug)]
pub struct LivePrices {
    records: Records,
    tiers: Vec<Tiers>,
    names: HashMap<String, usize>,
    listings: HashMap<String, Listing>,
}

#[derive(Debug, Default)]
struct Listing {
    maker: Option<usize>,
    agreed: Option<usize>,
}

impl LivePrices {
    pub(crate) fn parse(body: &[u8]) -> Option<Self> {
        let doc: Value = serde_json::from_slice(body).ok()?;
        let providers = doc.as_object()?;
        // Only canonical IDs distinguish makers from providers that just list models.
        let makers: HashSet<_> = providers
            .values()
            .filter_map(|entry| entry.get("models").and_then(Value::as_object))
            .flat_map(|models| models.values())
            .filter_map(|model| canonical_id(model).map(|(maker, _)| maker))
            .collect();
        let mut index = Self {
            records: Records::new(),
            tiers: Vec::new(),
            names: HashMap::new(),
            listings: HashMap::new(),
        };
        let mut names = HashMap::new();
        let mut maker_listings = HashMap::new();
        let mut listings = HashMap::new();
        for (provider, entry) in providers {
            let Some(models) = entry.get("models").and_then(Value::as_object) else {
                continue;
            };
            let records = index.records.entry(provider.to_ascii_lowercase()).or_default();
            for (id, model) in models.iter().filter(|(_, m)| m.is_object()) {
                let record = index.tiers.len();
                index.tiers.push(tiers(model));
                records.insert(id.to_owned(), record);
                let canonical = canonical_id(model);
                // `qwen/image` at another maker is a model that this maker only hosts.
                let is_own = makers.contains(provider.as_str())
                    && id
                        .split_once('/')
                        .is_none_or(|(maker, _)| maker.eq_ignore_ascii_case(provider));
                if let Some(owner) = canonical.or_else(|| is_own.then_some((provider, id))) {
                    unique(&mut names, query_segment(owner.1), owner);
                }
                let alias = nonempty(model, "id").filter(|alias| *alias != id);
                if let Some(alias) = alias {
                    records.entry(alias.to_owned()).or_insert(record);
                }
                if let Some(canonical) = canonical {
                    if provider == canonical.0 {
                        unique(&mut maker_listings, id, record);
                    }
                    for id in [Some(id.as_str()), alias].into_iter().flatten() {
                        listing(&mut listings, query_segment(id), canonical, (provider, record));
                    }
                }
            }
        }
        if index.tiers.iter().all(Vec::is_empty) {
            return None;
        }
        index.names = index.resolve(names, |(maker, id)| index.record(maker, id));
        index.listings = index.resolve(listings, |((maker, id), variant)| {
            variant.or_else(|| index.record(maker, id)).map(|agreed| Listing {
                maker: None,
                agreed: Some(agreed),
            })
        });
        // Two makers listing the same id also disagree on its canonical model.
        for (id, maker) in maker_listings {
            if maker.is_some() {
                index.listings.entry(id.to_owned()).or_default().maker = maker;
            }
        }
        Some(index)
    }

    fn resolve<T, U>(&self, entries: HashMap<&str, Option<T>>, find: impl Fn(T) -> Option<U>) -> HashMap<String, U> {
        entries
            .into_iter()
            .filter_map(|(name, entry)| Some((name.to_owned(), find(entry?)?)))
            .collect()
    }

    fn record(&self, provider: &str, model: &str) -> Option<usize> {
        self.records.get(provider)?.get(model).copied()
    }

    fn listed(&self, model: &str, segment: &str) -> Option<usize> {
        let exact = self.listings.get(model);
        if model == segment {
            let entry = exact?;
            entry.maker.or(entry.agreed)
        } else {
            exact
                .and_then(|entry| entry.maker)
                .or_else(|| self.listings.get(segment)?.agreed)
        }
    }

    pub fn rates(&self, provider: &str, model: &str, input_tokens: u64) -> Option<Rates> {
        at_model(provider, model, |model| {
            let segment = query_segment(model);
            let record = direct(provider, model, |maker, id| self.record(maker, id))
                .or_else(|| self.names.get(segment).copied())
                .or_else(|| self.listed(model, segment))?;
            let tiers = &self.tiers[record];
            tiers
                .iter()
                .rfind(|(above, _)| *above < input_tokens)
                .or_else(|| tiers.first())
                .map(|(_, rates)| *rates)
        })
    }
}

fn nonempty<'a>(model: &'a Value, key: &str) -> Option<&'a str> {
    model.get(key)?.as_str().filter(|value| !value.is_empty())
}

fn canonical_id(model: &Value) -> Option<Canonical<'_>> {
    nonempty(model, "canonical_model_id")?.split_once('/')
}

/// `None` records disagreement, including when more entries with the same name follow it.
fn unique<'a, T: Copy + PartialEq>(entries: &mut HashMap<&'a str, Option<T>>, key: &'a str, value: T) {
    entries
        .entry(key)
        .and_modify(|old| {
            if *old != Some(value) {
                *old = None;
            }
        })
        .or_insert(Some(value));
}

type Canonical<'a> = (&'a str, &'a str);
type Listings<'a> = HashMap<&'a str, Option<(Canonical<'a>, Option<usize>)>>;

fn listing<'a>(entries: &mut Listings<'a>, key: &'a str, canonical: Canonical<'a>, (provider, record): (&str, usize)) {
    let variant = (provider == canonical.0).then_some(record);
    match entries.entry(key) {
        Entry::Vacant(slot) => {
            slot.insert(Some((canonical, variant)));
        }
        Entry::Occupied(mut slot) => {
            let Some((old, own)) = slot.get_mut() else { return };
            if *old != canonical {
                slot.insert(None);
            } else if own.is_none() {
                *own = variant;
            }
        }
    }
}

fn tiers(model: &Value) -> Tiers {
    let Some(cost) = model.get("cost") else {
        return Vec::new();
    };
    let Some(base) = rates(cost) else { return Vec::new() };
    let mut out = vec![(0, base)];
    if let Some(tiers) = cost.get("tiers").and_then(Value::as_array) {
        out.extend(tiers.iter().filter_map(|tier| {
            if tier
                .pointer("/tier/type")
                .is_some_and(|kind| kind.as_str() != Some("context"))
            {
                return None;
            }
            let above = tier.pointer("/tier/size")?.as_u64().filter(|n| *n > 0)?;
            Some((above, step(tier, base)?))
        }));
    } else if let Some(rates) = cost.get("context_over_200k").and_then(|tier| step(tier, base)) {
        out.push((200_000, rates));
    }
    out.sort_by_key(|(above, _)| *above);
    out
}

fn rates(cost: &Value) -> Option<Rates> {
    let rates = ["input", "output", "cache_read", "cache_write"]
        .map(|key| decimal(&cost.get(key)?.as_number()?.to_string(), MAX_RATE));
    (rates[0].is_some() || rates[1].is_some()).then_some(rates)
}

fn step(cost: &Value, base: Rates) -> Option<Rates> {
    let mut step = rates(cost)?;
    step[0] = step[0].or(base[0]);
    step[1] = step[1].or(base[1]);
    Some(step)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ck_config::model_prices::Decimal;

    #[test]
    fn model_prices_live_list_only_makers_own_entries_without_a_canonical_id() {
        let list = LivePrices::parse(
            br#"{
            "maker":{"models":{
                "new":{"cost":{"input":2}},
                "Maker/prefixed":{"cost":{"input":3}},
                "another/hosted":{"cost":{"input":0}}
            }},
            "reseller":{"models":{
                "existing":{"canonical_model_id":"maker/existing"},
                "new":{"cost":{"input":7}},
                "reseller-only":{"cost":{"input":9}}
            }}
        }"#,
        )
        .unwrap();
        for model in ["reseller-only", "hosted"] {
            assert!(list.rates("other", model, 0).is_none(), "{model}");
        }
        for (model, rate) in [("new", 2_000_000_000), ("prefixed", 3_000_000_000)] {
            let input = list.rates("other", model, 0).unwrap()[0].unwrap();
            assert_eq!(input.rate(Decimal::ONE), rate, "{model}");
        }
    }

    #[test]
    fn model_prices_live_list_uses_only_context_tiers() {
        let list = LivePrices::parse(
            br#"{"openai":{"models":{"fixture":{"cost":{
                "input":1,
                "tiers":[
                    {"tier":{"type":"context","size":100},"input":2},
                    {"tier":{"size":200},"input":3},
                    {"tier":{"type":"batch","size":300},"input":4},
                    {"tier":{"type":null,"size":400},"input":5}
                ]
            }}}}}"#,
        )
        .unwrap();
        for (size, rate) in [(100, 1), (101, 2), (200, 2), (201, 3), (301, 3), (401, 3)] {
            let input = list.rates("codex", "fixture", size).unwrap()[0].unwrap();
            assert_eq!(input.rate(Decimal::ONE), rate * 1_000_000_000, "{size}");
        }
    }

    #[test]
    fn model_prices_live_list_prefers_the_maker_and_respects_ambiguity() {
        let list = LivePrices::parse(
            br#"{
            "anthropic":{"models":{
                "native":{"id":"native-latest","cost":{"input":1,"output":4,
                    "tiers":[{"tier":{"size":100},"input":2,"output":5,"cache_read":0.5}]}},
                "both":{"cost":{"input":2}},
                "fast":{"canonical_model_id":"anthropic/native","cost":{"input":3}}
            }},
            "openai":{"models":{"both":{"cost":{"input":5}}}},
            "reseller":{"models":{
                "both":{"canonical_model_id":"anthropic/both","cost":{"input":666}},
                "other-name":{"canonical_model_id":"anthropic/native","cost":{"input":666}},
                "fast":{"canonical_model_id":"anthropic/native","cost":{"input":666}},
                "ambiguous":{"canonical_model_id":"anthropic/native","cost":{"input":666}}
            }},
            "also-reseller":{"models":{
                "ambiguous":{"canonical_model_id":"openai/both","cost":{"input":666}}
            }}
        }"#,
        )
        .unwrap();
        let input = |provider, model| Some(list.rates(provider, model, 0)?[0]?.rate(Decimal::ONE));
        for (provider, model, rate) in [
            ("claude", "both", 2),
            ("codex", "both", 5),
            ("other", "openai/both", 5),
            ("other", "native", 1),
            ("claude", "native-latest", 1),
            ("other", "other-name", 1),
            ("other", "fast", 3),
            ("antigravity", "native-high", 1),
        ] {
            assert_eq!(input(provider, model), Some(rate * 1_000_000_000), "{provider}/{model}");
        }
        assert_eq!(input("unknown", "ambiguous"), None);
        let rates = |size| {
            list.rates("claude", "native-latest", size)
                .unwrap()
                .map(|p| p.map(|p| p.rate(Decimal::ONE)))
        };
        assert_eq!(rates(100), [Some(1_000_000_000), Some(4_000_000_000), None, None]);
        assert_eq!(
            rates(101),
            [Some(2_000_000_000), Some(5_000_000_000), Some(500_000_000), None]
        );
        assert!(LivePrices::parse(br#"{"openai":{"models":{"empty":{"cost":{"cache_read":0}}}}}"#).is_none());
    }
}
