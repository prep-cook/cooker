//! What a model's tokens cost at its maker's own API: the list prices of the bundled
//! models.dev snapshot, in whole nano-dollars per token.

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
/// tokens. The generator fills a cache price that the source does not name with the input price.
#[derive(Clone, Copy, Debug)]
pub struct Prices<'a>(&'a [[u32; 6]]);

/// The date of the bundled prices, `YYYY-MM-DD`.
pub fn as_of() -> &'static str {
    let at = bundled::MODELS_DEV_GENERATED_AT;
    at.split_once('T').map_or(at, |(date, _)| date)
}

/// The prices of `model`, as `provider` calls it upstream; `None` when they are not known.
pub fn find(provider: &str, model: &str) -> Option<Prices<'static>> {
    lookup(bundled::index(), provider, model)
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
    let level = ["-minimal", "-low", "-medium", "-high"]
        .iter()
        .find_map(|level| model.strip_suffix(level));
    let base = level.filter(|_| provider == "antigravity");
    one(index, provider, model).or_else(|| one(index, provider, base?))
}

fn one<'a>(index: Index<'a>, provider: &str, model: &str) -> Option<Prices<'a>> {
    maker(provider)
        .and_then(|maker| index.models_dev_record(maker, model))
        .or_else(|| {
            model
                .split_once('/')
                .and_then(|(maker, id)| index.models_dev_record(maker, id))
        })
        .or_else(|| named(index, model))
        .or_else(|| listed(index, model))
        .and_then(|record| at(index, record))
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
    /// The cost of `tokens` in nano-dollars. The size of the whole input picks the row for all
    /// of them.
    pub fn cost(self, tokens: Tokens) -> u64 {
        let row = self.0.iter().rfind(|row| u64::from(row[1]) < tokens.input);
        let [_, _, input, cached_input, cache_write, output] = *row.unwrap_or(&self.0[0]);
        let uncached = (tokens.input)
            .saturating_sub(tokens.cached_input)
            .saturating_sub(tokens.cache_write);
        [
            (uncached, input),
            (tokens.cached_input, cached_input),
            (tokens.cache_write, cache_write),
            (tokens.output, output),
        ]
        .into_iter()
        .fold(0, |sum: u64, (count, price)| {
            sum.saturating_add(count.saturating_mul(price.into()))
        })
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

    fn cost(provider: &str, model: &str, [input, cached_input, cache_write, output]: [u64; 4]) -> Option<u64> {
        let data = IndexData::build(&tables(), false);
        let tokens = Tokens {
            input,
            cached_input,
            cache_write,
            output,
        };
        lookup(data.view(), provider, model).map(|prices| prices.cost(tokens))
    }

    #[test]
    fn each_kind_of_token_has_its_own_price() {
        // 700 at 3,000 and 200 at 300 and 100 at 3,750 and 50 at 15,000 nano-dollars.
        let tokens = [1_000, 200, 100, 50];
        assert_eq!(
            cost("claude", "claude-a", tokens),
            Some(2_100_000 + 60_000 + 375_000 + 750_000)
        );
        assert_eq!(cost("claude", "claude-a-latest", tokens), Some(3_285_000));
        // No price of a cache write, so the 100 cost what input costs: 800 at 2,500, 200 at 250.
        assert_eq!(cost("codex", "gpt-a", tokens), Some(2_000_000 + 50_000 + 750_000));
        assert_eq!(cost("claude", "claude-a", [0; 4]), Some(0));
        assert_eq!(cost("claude", "claude-a", [u64::MAX, 0, 0, 1]), Some(u64::MAX));
    }

    #[test]
    fn an_input_above_the_size_makes_every_token_dearer() {
        assert_eq!(
            cost("claude", "claude-a", [200_000, 0, 0, 10]),
            Some(600_000_000 + 150_000)
        );
        // The cached tokens count towards the size: 101 at 6,000, 199,900 at 600, 10 at 22,500.
        assert_eq!(
            cost("claude", "claude-a", [200_001, 199_900, 0, 10]),
            Some(606_000 + 119_940_000 + 225_000)
        );
        // Sizes that the source names replace the general one of 200,000.
        assert_eq!(cost("codex", "gpt-a", [272_000, 0, 0, 0]), Some(680_000_000));
        // The 1 written costs the input price of its own step.
        assert_eq!(cost("codex", "gpt-a", [272_001, 0, 1, 0]), Some(1_360_005_000));
    }

    #[test]
    fn a_providers_own_id_has_the_price_of_the_one_model_it_stands_for() {
        let one = [1, 0, 0, 0];
        for model in ["claude-a@1", "vendor/claude-a@1"] {
            assert_eq!(
                cost("some-group", model, one),
                Some(3_000),
                "{model}: not the reseller's"
            );
        }
        assert_eq!(
            cost("some-group", "claude-a-fast", one),
            Some(9_000),
            "its maker's own entry"
        );
        assert_eq!(cost("some-group", "best", one), None, "two models");
        assert_eq!(cost("some-group", "homeless", one), None, "its maker has no price");
    }

    #[test]
    fn a_model_is_priced_at_its_maker_or_not_at_all() {
        let one = [1, 0, 0, 0];
        assert_eq!(cost("antigravity", "claude-a", one), Some(3_000), "not a Google model");
        assert_eq!(cost("some-group", "gpt-a", one), Some(2_500));
        assert_eq!(cost("some-group", "openai/gpt-a", one), Some(2_500));
        assert_eq!(
            cost("some-group", "openai/shared", one),
            Some(2_000),
            "its maker is named"
        );
        assert_eq!(cost("claude", "shared", one), Some(1_000));
        assert_eq!(
            cost("antigravity", "claude-a-high", one),
            Some(3_000),
            "a reasoning level"
        );
        assert_eq!(cost("claude", "claude-a-high", one), None);
        for model in ["shared", "unpriced", "lonely", "unknown", ""] {
            assert_eq!(cost("some-group", model, one), None, "{model}");
        }
        for model in ["unpriced", "no-output-price"] {
            assert_eq!(cost("codex", model, one), None, "{model}");
        }
    }
}
