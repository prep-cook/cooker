//! Prices supplied by the operator, in dollars per million tokens.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use serde_yaml_ng::Value;

use crate::gostr::GoStr;
use crate::wildcard::wildcard;
use crate::{Config, ValidationPath, resources::FAMILIES};

pub const MAX_RATE: u64 = 1_000_000;
pub const MEMBERS: [&str; 4] = ["input", "output", "cache-read", "cache-write"];
pub type Rates = [Option<Decimal>; 4];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelPrices {
    pub models: Rules,
    groups: BTreeMap<(&'static str, usize), Arc<GroupPrices>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupPrices {
    pub multiplier: Option<Decimal>,
    pub models: Rules,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rules(Vec<(String, Rates)>);

impl Rules {
    pub fn rates(&self, model: &str) -> Rates {
        let mut rates = [None; 4];
        if self.0.is_empty() {
            return rates;
        }
        let model = model.go_lower();
        for (pattern, patch) in &self.0 {
            if wildcard(pattern, &model) {
                for (rate, member) in rates.iter_mut().zip(patch) {
                    *rate = member.or(*rate);
                }
            }
        }
        rates
    }
}

impl ModelPrices {
    pub fn group(&self, family: &'static str, index: usize) -> Option<&GroupPrices> {
        self.groups.get(&(family, index)).map(Arc::as_ref)
    }

    pub fn shared_group(&self, family: &'static str, index: usize) -> Option<Arc<GroupPrices>> {
        self.groups.get(&(family, index)).cloned()
    }

    pub(super) fn read(doc: &Value) -> anyhow::Result<Self> {
        let models = rules(doc.get("model-prices"), "/model-prices", "model-prices")?;
        let mut groups = BTreeMap::new();
        for family in FAMILIES {
            let entries = doc
                .get("api-keys")
                .and_then(|keys| keys.get(family))
                .and_then(Value::as_sequence);
            for (i, group) in entries.into_iter().flatten().enumerate() {
                let Some(prices) = group.get("prices").filter(|v| !v.is_null()) else {
                    continue;
                };
                let ptr = format!("/api-keys/{family}/{i}/prices");
                let path = format!("api-keys.{family}[{i}].prices");
                groups.insert(
                    (family, i),
                    Arc::new(GroupPrices {
                        multiplier: number(prices, "multiplier", 1000, &ptr, &path)?,
                        models: rules(
                            prices.get("models"),
                            &format!("{ptr}/models"),
                            &format!("{path}.models"),
                        )?,
                    }),
                );
            }
        }
        Ok(Self { models, groups })
    }
}

impl Config {
    pub fn provider_group_id(&self, family: &str, index: usize) -> Option<&str> {
        self.provider_group_ids.get(family)?.get(index).map(String::as_str)
    }
}

fn rules(value: Option<&Value>, ptr: &str, path: &str) -> anyhow::Result<Rules> {
    let mut rules = Vec::new();
    let mut seen = BTreeSet::new();
    for (i, entry) in value.and_then(Value::as_sequence).into_iter().flatten().enumerate() {
        let ptr = format!("{ptr}/{i}");
        let path = format!("{path}[{i}]");
        let pattern = entry
            .get("match")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ValidationPath::at(
                    anyhow::anyhow!("{path}.match must be a non-empty glob"),
                    format!("{ptr}/match"),
                )
            })?
            .go_lower();
        if !seen.insert(pattern.clone()) {
            return Err(ValidationPath::at(
                anyhow::anyhow!("{path}.match duplicates an earlier pattern, ignoring case"),
                format!("{ptr}/match"),
            ));
        }
        let mut rates = [None; 4];
        for (rate, key) in rates.iter_mut().zip(MEMBERS) {
            *rate = number(entry, key, MAX_RATE, &ptr, &path)?;
        }
        rules.push((pattern, rates));
    }
    Ok(Rules(rules))
}

fn number(entry: &Value, key: &str, max: u64, ptr: &str, path: &str) -> anyhow::Result<Option<Decimal>> {
    let Some(value) = entry.get(key) else { return Ok(None) };
    let rate = match value {
        Value::Number(n) => decimal(&n.to_string(), max),
        _ => None,
    };
    rate.map(Some).ok_or_else(|| {
        ValidationPath::at(
            anyhow::anyhow!("{path}.{key} must be a finite decimal between 0 and {max}"),
            format!("{ptr}/{key}"),
        )
    })
}

/// A nonnegative decimal rate or multiplier, kept exact until the product is rounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decimal {
    digits: u64,
    places: u32,
}

impl Decimal {
    pub const ONE: Self = Self { digits: 1, places: 0 };

    pub const fn thousandths(digits: u32) -> Self {
        Self {
            digits: digits as u64,
            places: 3,
        }
    }

    pub(crate) fn positive_limit_nano_usd(self) -> Option<u64> {
        (self.digits > 0 && self.places <= 6).then(|| self.rate(Self::ONE))
    }

    /// Multiply and round half up to billionths of a dollar per million tokens.
    pub fn rate(self, multiplier: Self) -> u64 {
        let product = u128::from(self.digits) * u128::from(multiplier.digits);
        let places = self.places + multiplier.places;
        let scaled = if places <= 9 {
            product * 10_u128.pow(9 - places)
        } else if let Some(divisor) = 10_u128.checked_pow(places - 9) {
            product / divisor + u128::from(product % divisor >= divisor / 2)
        } else {
            0
        };
        u64::try_from(scaled).expect("validated rates and multipliers fit")
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.places == 0 {
            return write!(f, "{}", self.digits);
        }
        let digits = self.digits.to_string();
        let places = self.places as usize;
        if let Some(i) = digits.len().checked_sub(places).filter(|&i| i > 0) {
            write!(f, "{}.{}", &digits[..i], &digits[i..])
        } else {
            write!(f, "0.{:0>places$}", digits)
        }
    }
}

/// Parse the decimal form of a YAML or JSON number without scaling a binary float.
pub fn decimal(text: &str, max: u64) -> Option<Decimal> {
    let (digits, exp) = match text.split_once(['e', 'E']) {
        Some((digits, exp)) => (digits, exp.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let fraction = fraction.trim_end_matches('0');
    let mut bytes = whole.bytes().chain(fraction.bytes());
    if whole.is_empty() || !bytes.clone().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut digits = bytes.try_fold(0_u64, |n, b| n.checked_mul(10)?.checked_add(u64::from(b - b'0')))?;
    let places = i32::try_from(fraction.len()).ok()?.checked_sub(exp)?;
    if digits == 0 {
        return Some(Decimal { digits, places: 0 });
    }
    if places < 0 {
        digits = digits.checked_mul(10_u64.checked_pow(places.unsigned_abs())?)?;
    }
    let mut places = u32::try_from(places).unwrap_or_default();
    while places != 0 && digits.is_multiple_of(10) {
        digits /= 10;
        places -= 1;
    }
    let limit = 10_u64.checked_pow(places).and_then(|scale| max.checked_mul(scale));
    limit
        .is_none_or(|max| digits <= max)
        .then_some(Decimal { digits, places })
}

/// Format a nonnegative rate in dollars per million tokens.
pub fn format_rate(mut digits: u64) -> String {
    let mut places = 9;
    while places > 0 && digits.is_multiple_of(10) {
        places -= 1;
        digits /= 10;
    }
    Decimal { digits, places }.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_prices_refuse_invalid_values_at_the_member() {
        for value in ["-1", ".inf", ".nan", "1000001", "null", "1e40"] {
            let err = Config::parse(&format!("model-prices: [{{match: m, input: {value}}}]")).unwrap_err();
            assert_eq!(
                err.downcast_ref::<ValidationPath>().unwrap().pointer,
                "/model-prices/0/input"
            );
        }
        let err = Config::parse("api-keys: {xai: [{keys: [], prices: {multiplier: 1000.01}}]}").unwrap_err();
        assert_eq!(
            err.downcast_ref::<ValidationPath>().unwrap().pointer,
            "/api-keys/xai/0/prices/multiplier"
        );
    }

    #[test]
    fn model_prices_refuse_case_duplicate_patterns_at_the_second_match() {
        for (yaml, pointer) in [
            (
                "model-prices: [{match: 'Vendor/*', input: 1}, {match: 'vendor/*', output: 2}]",
                "/model-prices/1/match",
            ),
            (
                "api-keys: {xai: [{keys: [], prices: {models: [{match: 'Vendor/*'}, {match: 'vendor/*'}]}}]}",
                "/api-keys/xai/0/prices/models/1/match",
            ),
        ] {
            let err = Config::parse(yaml).unwrap_err();
            assert_eq!(err.downcast_ref::<ValidationPath>().unwrap().pointer, pointer);
        }
    }

    #[test]
    fn model_prices_decimals_keep_the_digits_that_affect_the_result() {
        let rate = |text| decimal(text, MAX_RATE).unwrap();
        assert_eq!(rate("999999.123456789").rate(Decimal::ONE), 999_999_123_456_789);
        assert_eq!(rate("5e-13").rate(rate("1000")), 1);
        assert_eq!(rate("0.0000000005004").rate(rate("0.9995")), 1);
        assert_eq!(rate("1e-308").rate(rate("9.9e-20")), 0);
        assert!(decimal("1000.0000000000001", 1000).is_none());
        assert_eq!(rate("123e-12").to_string(), "0.000000000123");
        assert_eq!(format_rate(1_002_003_400), "1.0020034");
    }
}
