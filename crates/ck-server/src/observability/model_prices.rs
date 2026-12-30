//! Price usage at settlement with the attempt's group rates and the current list and global rules.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use ck_config::model_prices::{Decimal, GroupPrices, Rates, Rules};
use ck_model_catalog::metadata::prices::{self, LivePrices, Tokens};

/// Billionths of a dollar per million tokens.
pub(crate) type Price = [u64; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    KeyGroup,
    Model,
    List,
    BuiltIn,
}

pub(crate) const NO_PRICE: &str =
    "The model has no price for both input and output. An operator can set one in model-prices.";

pub(crate) struct Resolved {
    /// Missing rates count as zero in reports but cannot enforce a spending limit.
    pub(crate) both: bool,
    pub(crate) price: Option<Price>,
    pub(crate) origin: Option<Origin>,
    pub(crate) default: Option<[Option<u64>; 4]>,
}

/// Each successful refresh replaces the live list, its source and its date together.
#[derive(Clone, Default)]
pub(crate) struct PriceList {
    live: Option<Live>,
    pub(crate) error: Option<&'static str>,
}

#[derive(Clone)]
struct Live {
    prices: Arc<LivePrices>,
    source: String,
    at: DateTime<Utc>,
}

impl PriceList {
    pub(crate) fn refreshed(prices: LivePrices, source: &str, at: DateTime<Utc>) -> Self {
        // Credentials in a source URL are not part of its public name.
        let shown = url::Url::parse(source)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .map_or_else(
                || source.to_owned(),
                |mut url| {
                    let _ = url.set_username("");
                    let _ = url.set_password(None);
                    url.set_query(None);
                    url.set_fragment(None);
                    url.into()
                },
            );
        Self {
            live: Some(Live {
                prices: Arc::new(prices),
                source: shown,
                at,
            }),
            error: None,
        }
    }

    pub(crate) fn as_of(&self) -> String {
        self.live
            .as_ref()
            .map_or_else(|| prices::as_of().to_owned(), |live| live.at.date_naive().to_string())
    }

    pub(crate) fn source(&self) -> &str {
        self.live.as_ref().map_or("built_in", |live| live.source.as_str())
    }

    pub(crate) fn updated_at(&self) -> Option<String> {
        Some(
            self.live
                .as_ref()?
                .at
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        )
    }

    fn base(&self, provider: &str, model: &str, input: u64) -> (Rates, Option<Origin>) {
        if let Some(rates) = self
            .live
            .as_ref()
            .and_then(|live| live.prices.rates(provider, model, input))
        {
            return (rates, Some(Origin::List));
        }
        prices::find(provider, model, input).map_or(([None; 4], None), |rates| (rates, Some(Origin::BuiltIn)))
    }

    pub(crate) fn resolve(
        &self,
        provider: &str,
        model: &str,
        input: u64,
        rules: &Rules,
        group: Option<&GroupPrices>,
    ) -> Resolved {
        let (base, origin) = self.base(provider, model, input);
        let own = rules.rates(model);
        let group_rates = group.map_or([None; 4], |g| g.models.rates(model));
        let multiplier = group.and_then(|g| g.multiplier).unwrap_or(Decimal::ONE);
        let effective = std::array::from_fn(|i| {
            group_rates[i]
                .map(|rate| rate.rate(Decimal::ONE))
                .or_else(|| own[i].or(base[i]).map(|rate| rate.rate(multiplier)))
        });
        let both = effective[0].is_some() && effective[1].is_some();
        let price = complete(effective);
        let origin = price.and_then(|_| {
            if group_rates.iter().any(Option::is_some) {
                Some(Origin::KeyGroup)
            } else if own.iter().any(Option::is_some) {
                Some(Origin::Model)
            } else {
                origin
            }
        });
        let default =
            (base[0].is_some() || base[1].is_some()).then(|| base.map(|rate| rate.map(|r| r.rate(Decimal::ONE))));
        Resolved {
            both,
            price,
            origin,
            default,
        }
    }
}

fn complete([input, output, read, write]: [Option<u64>; 4]) -> Option<Price> {
    if input.is_none() && output.is_none() {
        return None;
    }
    let input = input.unwrap_or_default();
    Some([
        input,
        output.unwrap_or_default(),
        read.unwrap_or(input),
        write.unwrap_or(input),
    ])
}

/// Round once, after adding the four token charges, to whole nano-dollars.
pub(crate) fn cost(price: Price, tokens: Tokens) -> u64 {
    let total = price
        .into_iter()
        .zip(tokens.parts())
        .fold(0_u128, |sum, (rate, count)| {
            sum.saturating_add(u128::from(rate) * u128::from(count))
        });
    u64::try_from(total.saturating_add(500_000) / 1_000_000).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ck_config::Config;

    #[test]
    fn official_image_rates_use_the_bundled_openai_model_scope() {
        let list = PriceList::default();
        let default = |provider: &str, model: &str| list.resolve(provider, model, 0, &Rules::default(), None).default;
        let official = Some([Some(5_000_000_000), Some(30_000_000_000), Some(1_250_000_000), None]);
        for model in [
            "gpt-image-2.5-flare",
            "gpt-image-2.5-sunburst",
            "gpt-image-2.6-flare",
            "gpt-image-2.6-sunburst",
        ] {
            assert_eq!(default("codex", model), official, "{model}");
            assert_eq!(default("codex", &format!("openai/{model}")), official, "{model}");
            for (provider, name) in [
                ("openai-compatible-fixture", model.to_owned()),
                ("openai-compatible-fixture", format!("openai/{model}")),
                ("xai", model.to_owned()),
                ("openai-compatible-fixture", format!("{model}@fixture")),
            ] {
                assert_eq!(
                    default(provider, &name),
                    default(provider, &name.replace(model, "gpt-image-2")),
                    "{provider}: {name}"
                );
            }
        }
        for model in [
            "gpt-image-2.5",
            "gpt-image-2.6",
            "gpt-6-chat-thinking",
            "codex-auto-review",
        ] {
            assert_eq!(default("codex", model), None, "{model}");
        }
    }

    #[test]
    fn model_prices_apply_each_member_in_order_and_keep_unreplaced_tiers() {
        let config = Config::parse(
            r#"
model-prices:
  - {match: 'gpt-*', input: 2, output: 9}
  - {match: gpt-5.4, input: 0}
api-keys:
  codex:
    - keys: [{api-key: fixture}]
      prices:
        multiplier: 2
        models: [{match: gpt-5.4, output: 7}]
"#,
        )
        .unwrap();
        let list = PriceList::default();
        let group = config.model_prices.group("codex", 0);
        let rules = &config.model_prices.models;
        let quote = list.resolve("codex", "gpt-5.4", 272_001, rules, group);
        assert_eq!(quote.origin, Some(Origin::KeyGroup));
        // List tier: $5 input, $22.50 output, $0.50 cache read, no cache write rate.
        assert_eq!(
            quote.default,
            Some([Some(5_000_000_000), Some(22_500_000_000), Some(500_000_000), None])
        );
        assert_eq!(quote.price, Some([0, 7_000_000_000, 1_000_000_000, 0]));
        let ordinary = list.resolve("codex", "gpt-5.4", 272_000, rules, None);
        assert_eq!(ordinary.origin, Some(Origin::Model));
        assert_eq!(ordinary.price, Some([0, 9_000_000_000, 250_000_000, 0]));
    }

    #[test]
    fn model_prices_match_case_insensitively_across_slashes_in_both_lists() {
        let config = Config::parse(
            r#"
model-prices: [{match: 'VENDOR/*-V2', input: 2, output: 9}]
api-keys:
  codex:
    - keys: [{api-key: fixture}]
      prices:
        models: [{match: 'vendor/*/MODEL-*', output: 7}]
"#,
        )
        .unwrap();
        let prices = &config.model_prices;
        let quote = PriceList::default().resolve(
            "codex",
            "Vendor/Family/Series/Model-v2",
            0,
            &prices.models,
            prices.group("codex", 0),
        );
        assert_eq!(quote.origin, Some(Origin::KeyGroup));
        assert_eq!(
            quote.price,
            Some([2_000_000_000, 7_000_000_000, 2_000_000_000, 2_000_000_000])
        );
    }

    #[test]
    fn model_prices_charge_each_token_kind_and_round_the_sum_once() {
        for (label, price, [input, cached_input, cache_write, output], expected) in [
            (
                "each rate",
                [3_000_000_000, 15_000_000_000, 300_000_000, 3_750_000_000],
                [1_000, 200, 100, 50],
                3_285_000,
            ),
            (
                "free input",
                [0, 7_000_000_000, 1_000_000_000, 0],
                [272_001, 200_000, 20_000, 20_000],
                340_000_000,
            ),
            (
                "cache write at the input rate",
                [2_500_000_000, 15_000_000_000, 250_000_000, 2_500_000_000],
                [1_000, 200, 100, 50],
                2_800_000,
            ),
            ("no tokens", [3_000_000_000, 15_000_000_000, 0, 0], [0; 4], 0),
            ("round the total", [300_000, 300_000, 0, 0], [1, 0, 0, 1], 1),
            ("saturate", [u64::MAX; 4], [u64::MAX, 0, 0, u64::MAX], u64::MAX),
        ] {
            assert_eq!(
                cost(
                    price,
                    Tokens {
                        input,
                        cached_input,
                        cache_write,
                        output
                    }
                ),
                expected,
                "{label}"
            );
        }
    }
}
