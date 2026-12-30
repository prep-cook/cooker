//! Find a model's token rates in the bundled, refreshed or official price lists.

use ck_config::model_prices::{Decimal, Rates};

mod live;
mod official;
pub use live::LivePrices;

use super::index::{Index, SEG_CANONICAL, SEG_MODELS_DEV};
use super::{bundled, query_segment};

/// The tokens of one report. The two cached parts are included in `input`, and reasoning in
/// `output`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tokens {
    pub input: u64,
    pub cached_input: u64,
    pub cache_write: u64,
    pub output: u64,
}

/// The prices of one model: `[record, above, input, cached input, cache write, output]`, the
/// first row from the first token on and each further one for an input of more than `above`
/// tokens. A missing cache rate is marked with `u32::MAX`.
#[derive(Clone, Copy, Debug)]
struct Prices<'a>(&'a [[u32; 6]]);

/// The date of the bundled prices, `YYYY-MM-DD`.
pub fn as_of() -> &'static str {
    let at = bundled::MODELS_DEV_GENERATED_AT;
    at.split_once('T').map_or(at, |(date, _)| date)
}

/// The bundled rates, or published maker rates when the bundled list has none.
pub fn find(provider: &str, model: &str, input_tokens: u64) -> Option<Rates> {
    lookup(bundled::index(), provider, model)
        .map(|prices| prices.rates(input_tokens))
        .or_else(|| at_model(provider, model, official::rates))
}

/// The models.dev provider that is the own API of the maker whose models `provider` serves.
/// `None` for one that serves the models of several makers.
fn maker(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "claude" => "anthropic",
        "codex" => "openai",
        "gemini" | "gemini-interactions" | "vertex" | "aistudio" | "antigravity" => "google",
        "xai" => "xai",
        "kimi" => "moonshotai",
        "meta" => "meta",
        _ => return None,
    })
}

/// The model at the maker of `provider`, else at the maker that the model's id names, as
/// Antigravity also serves Claude, else at the one that models.dev's providers name for the id.
/// Antigravity lists a model once for each reasoning level, which its maker does not.
fn lookup<'a>(index: Index<'a>, provider: &str, model: &str) -> Option<Prices<'a>> {
    at_model(provider, model, |model| one(index, provider, model))
}

fn at_model<T>(provider: &str, model: &str, one: impl Fn(&str) -> Option<T>) -> Option<T> {
    let level = ["-minimal", "-low", "-medium", "-high"]
        .iter()
        .find_map(|level| model.strip_suffix(level));
    let base = level.filter(|_| provider == "antigravity");
    one(model).or_else(|| one(base?))
}

fn one<'a>(index: Index<'a>, provider: &str, model: &str) -> Option<Prices<'a>> {
    direct(provider, model, |maker, id| index.models_dev_record(maker, id))
        .or_else(|| named(index, model))
        .or_else(|| listed(index, model))
        .and_then(|record| at(index, record))
}

fn direct<T>(provider: &str, model: &str, record: impl Fn(&str, &str) -> Option<T>) -> Option<T> {
    maker(provider).and_then(|maker| record(maker, model)).or_else(|| {
        let (maker, id) = model.split_once('/')?;
        record(maker, id)
    })
}

/// The record of `model` at its maker, when the id is that of exactly one maker's model.
fn named(index: Index<'_>, model: &str) -> Option<u32> {
    let hits = index.get(SEG_CANONICAL, query_segment(model), 0);
    let [hit] = hits.as_slice() else { return None };
    let (maker, id) = hit.source_key.split_once('/')?;
    index.models_dev_record(maker, id)
}

/// The record at its maker of the model that providers list as `model`, when all that name a
/// canonical model for this id name the same one. The maker's own entry of the id goes before
/// that of the canonical model: a faster variant has other prices.
fn listed(index: Index<'_>, model: &str) -> Option<u32> {
    let hits = index.get(SEG_MODELS_DEV, query_segment(model), 0);
    let mut canonicals = hits.iter().filter_map(|hit| hit.canonical);
    let canonical = canonicals.next()?;
    if canonicals.any(|other| other != canonical) {
        return None;
    }
    let (maker, id) = canonical.split_once('/')?;
    (hits.iter().find(|hit| hit.provider == maker).map(|hit| hit.record)).or_else(|| index.models_dev_record(maker, id))
}

fn at(index: Index<'_>, record: u32) -> Option<Prices<'_>> {
    let rows = index.prices;
    let first = rows.partition_point(|row| row[0] < record);
    let count = rows[first..].partition_point(|row| row[0] == record);
    (count > 0).then(|| Prices(&rows[first..first + count]))
}

impl Prices<'_> {
    /// Select the list's rates for this input size.
    fn rates(self, input_tokens: u64) -> Rates {
        let row = self.0.iter().rfind(|row| u64::from(row[1]) < input_tokens);
        let [_, _, input, cache_read, cache_write, output] = *row.unwrap_or(&self.0[0]);
        [input, output, cache_read, cache_write].map(|value| (value != u32::MAX).then(|| Decimal::thousandths(value)))
    }
}

impl Tokens {
    pub fn parts(self) -> [u64; 4] {
        let uncached = self
            .input
            .saturating_sub(self.cached_input)
            .saturating_sub(self.cache_write);
        [uncached, self.output, self.cached_input, self.cache_write]
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::index_build::IndexData;
    use super::super::tables::SourceTables;
    use super::*;

    fn tables() -> SourceTables {
        let size = json!({"type": "context", "size": 272_000});
        let tiers = json!([{"input": 5, "output": 22.5, "cache_read": 0.5, "tier": size}]);
        let over = json!({"input": 6, "output": 22.5, "cache_read": 0.6, "cache_write": 7.5});
        SourceTables::from_value(json!({
            "modelsDev": {
                "providers": {
                    "anthropic": {"models": {
                        "claude-a": {"id": "claude-a-latest", "cost": {
                            "input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75, "context_over_200k": over,
                        }},
                        "shared": {"cost": {"input": 1, "output": 1}},
                        "claude-a-fast": {"canonical_model_id": "anthropic/claude-a", "cost": {"input": 9, "output": 9}},
                    }},
                    "openai": {"models": {
                        "gpt-a": {"cost": {"input": 2.5, "output": 15, "cache_read": 0.25, "tiers": tiers,
                            "context_over_200k": {"input": 99, "output": 99}}},
                        "no-output-price": {"cost": {"input": 1}},
                        "unpriced": {},
                        "shared": {"cost": {"input": 2, "output": 2}},
                    }},
                    "reseller": {"models": {
                        "claude-a": {"cost": {"input": 90, "output": 90}},
                        "claude-a@1": {
                            "canonical_model_id": "anthropic/claude-a", "cost": {"input": 90, "output": 90},
                        },
                        "claude-a-fast": {
                            "canonical_model_id": "anthropic/claude-a", "cost": {"input": 90, "output": 90},
                        },
                        "best": {"canonical_model_id": "anthropic/claude-a"},
                        "homeless": {"canonical_model_id": "homeless/lonely", "cost": {"input": 90, "output": 90}},
                    }},
                    "other-reseller": {"models": {
                        "vendor/claude-a@1": {"canonical_model_id": "anthropic/claude-a"},
                        "claude-a-fast": {},
                        "best": {"canonical_model_id": "openai/gpt-a"},
                    }},
                },
                "models": {
                    "anthropic/claude-a": {}, "openai/gpt-a": {}, "openai/unpriced": {}, "homeless/lonely": {},
                    "anthropic/shared": {}, "openai/shared": {},
                },
            },
        }))
    }

    fn rates(provider: &str, model: &str, input: u64) -> Option<Rates> {
        let data = IndexData::build(&tables(), false);
        lookup(data.view(), provider, model).map(|prices| prices.rates(input))
    }

    #[test]
    fn bundled_prices_select_token_rates_by_total_input_size() {
        for (provider, model, input, expected) in [
            (
                "claude",
                "claude-a",
                200_000,
                [Some(3_000), Some(15_000), Some(300), Some(3_750)],
            ),
            (
                "claude",
                "claude-a-latest",
                0,
                [Some(3_000), Some(15_000), Some(300), Some(3_750)],
            ),
            (
                "claude",
                "claude-a",
                200_001,
                [Some(6_000), Some(22_500), Some(600), Some(7_500)],
            ),
            ("codex", "gpt-a", 272_000, [Some(2_500), Some(15_000), Some(250), None]),
            ("codex", "gpt-a", 272_001, [Some(5_000), Some(22_500), Some(500), None]),
        ] {
            assert_eq!(
                rates(provider, model, input),
                Some(expected.map(|rate| rate.map(Decimal::thousandths)))
            );
        }
    }

    fn input_rate(provider: &str, model: &str) -> Option<u64> {
        Some(rates(provider, model, 0)?[0]?.rate(Decimal::ONE))
    }

    #[test]
    fn a_providers_own_id_has_the_price_of_the_one_model_it_stands_for() {
        for model in ["claude-a@1", "vendor/claude-a@1"] {
            assert_eq!(
                input_rate("some-group", model),
                Some(3_000_000_000),
                "{model}: not the reseller's"
            );
        }
        assert_eq!(
            input_rate("some-group", "claude-a-fast"),
            Some(9_000_000_000),
            "its maker's own entry"
        );
        assert!(rates("some-group", "best", 0).is_none(), "two models");
        assert!(rates("some-group", "homeless", 0).is_none(), "its maker has no price");
    }

    #[test]
    fn a_model_is_priced_at_its_maker_or_not_at_all() {
        for (provider, model, input) in [
            ("antigravity", "claude-a", 3_000_000_000),
            ("some-group", "gpt-a", 2_500_000_000),
            ("some-group", "openai/gpt-a", 2_500_000_000),
            ("some-group", "openai/shared", 2_000_000_000),
            ("claude", "shared", 1_000_000_000),
            ("antigravity", "claude-a-high", 3_000_000_000),
        ] {
            assert_eq!(input_rate(provider, model), Some(input), "{provider}/{model}");
        }
        assert!(rates("claude", "claude-a-high", 0).is_none());
        for model in ["shared", "unpriced", "lonely", "unknown", ""] {
            assert!(rates("some-group", model, 0).is_none(), "{model}");
        }
        for model in ["unpriced", "no-output-price"] {
            assert!(rates("codex", model, 0).is_none(), "{model}");
        }
    }
}
