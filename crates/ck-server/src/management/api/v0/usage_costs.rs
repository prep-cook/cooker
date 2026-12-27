//! `GET /admin/v0/usage/costs`: the tokens of the requests, and what they cost at list prices.

use std::sync::Arc;

use axum::extract::State;
use axum::response::Json;
use chrono::{Days, Local, NaiveDate};
use ck_model_catalog::metadata::prices;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use super::Errors;
use super::logs::refused;
use crate::management::api::Management;
use crate::management::api::admin::{AdminError, extract::AdminQuery};
use crate::management::api::logs::Refusal;
use crate::observability::usage_costs::{Counts, Group};

/// The most days of one answer, which is what the server keeps.
const MAX_DAYS: i64 = 90;
/// The days before the last one without `from`, which makes 30.
const DEFAULT_BEFORE: Days = Days::new(29);

/// Which days to answer, and by what to add them up.
#[derive(Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct CostQuery {
    /// First day, `YYYY-MM-DD` in the server's local time; 29 days before `to` when absent.
    from: Option<String>,
    /// Last day, at most 89 days after `from`; today when absent.
    to: Option<String>,
    /// What a row stands for: `day`, `client_key`, `provider` or `model`; `day` when absent.
    group: Option<String>,
}

/// Tokens, and what they cost at the list price of the maker's own API.
#[derive(Serialize, ToSchema)]
pub(crate) struct UsageCost {
    /// Attempts whose upstream reported usage. A request that was tried again can count more
    /// than once.
    requests: u64,
    /// Input tokens, those read from and written to a cache included.
    input_tokens: u64,
    /// Input tokens read from a cache.
    cached_input_tokens: u64,
    /// Input tokens written to a cache.
    cache_write_tokens: u64,
    /// Output tokens, reasoning and what the upstream counts only in its total included.
    output_tokens: u64,
    /// US dollars as a decimal number with nine places. Not a bill: an account may pay less or
    /// nothing.
    cost_usd: String,
    /// Input and output tokens of models without a known price, which `cost_usd` leaves out.
    unpriced_tokens: u64,
}

/// The usage of one group.
#[derive(Serialize, ToSchema)]
pub(crate) struct UsageCostRow {
    /// The day, the id of the `client-key` resource (empty for requests without a key), the
    /// provider, or the model that clients asked for (`other` past 500 models in a day).
    value: String,
    /// Its sums.
    #[serde(flatten)]
    cost: UsageCost,
}

/// What the requests of some days used.
#[derive(Serialize, ToSchema)]
pub(crate) struct UsageCosts {
    /// First day.
    from: String,
    /// Last day.
    to: String,
    /// What a row stands for.
    group: &'static str,
    /// Date of the list prices. They come with the server and apply to a request when it ends.
    prices_as_of: &'static str,
    /// The sums of all rows.
    #[serde(flatten)]
    total: UsageCost,
    /// One entry per value with usage, in the order of the values.
    rows: Vec<UsageCostRow>,
}

impl From<&Counts> for UsageCost {
    fn from(counts: &Counts) -> Self {
        const NANO: u64 = 1_000_000_000;
        Self {
            requests: counts.requests,
            input_tokens: counts.input_tokens,
            cached_input_tokens: counts.cached_input_tokens,
            cache_write_tokens: counts.cache_write_tokens,
            output_tokens: counts.output_tokens,
            cost_usd: format!("{}.{:09}", counts.cost_nano_usd / NANO, counts.cost_nano_usd % NANO),
            unpriced_tokens: counts.unpriced_tokens,
        }
    }
}

/// The first and the last day that `query` asks for.
fn days(query: &CostQuery, today: NaiveDate) -> Result<(NaiveDate, NaiveDate), Refusal> {
    let day = |name: &str, text: &str| {
        NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .map_err(|_| Refusal::query(&format!("invalid {name}: must be a date, YYYY-MM-DD")))
    };
    let to = query.to.as_deref().map_or(Ok(today), |to| day("to", to))?;
    let from = match &query.from {
        Some(from) => day("from", from)?,
        None => to.checked_sub_days(DEFAULT_BEFORE).unwrap_or(to),
    };
    match (to - from).num_days() {
        ..0 => Err(Refusal::query("invalid from: must not be after to")),
        0..MAX_DAYS => Ok((from, to)),
        _ => Err(Refusal::query("invalid from: at most 90 days can be asked for at once")),
    }
}

/// Usage and list prices
///
/// The tokens of the requests per day, client key, provider or model, and what the same tokens
/// cost at the maker's own API. The amount is a list price, not a bill. Answered from memory.
#[utoipa::path(
    get,
    path = "/admin/v0/usage/costs",
    operation_id = "getUsageCosts",
    tag = "usage",
    params(CostQuery),
    responses(
        (status = 200, description = "The sums.", body = UsageCosts,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
    ),
)]
pub(super) async fn usage_costs(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<CostQuery>,
) -> Result<Json<UsageCosts>, AdminError> {
    let (group, by) = match query.group.as_deref() {
        None | Some("day") => ("day", Group::Day),
        Some("client_key") => ("client_key", Group::ClientKey),
        Some("provider") => ("provider", Group::Provider),
        Some("model") => ("model", Group::Model),
        Some(_) => {
            let refusal = Refusal::query("invalid group: must be day, client_key, provider or model");
            return Err(refused(&state, refusal));
        }
    };
    let (from, to) = days(&query, Local::now().date_naive()).map_err(|refusal| refused(&state, refusal))?;
    let counts = state.rt.costs.report(from..=to, by);
    let mut total = Counts::default();
    counts.values().for_each(|row| total.add(row));
    let rows = (counts.iter()).map(|(value, row)| UsageCostRow {
        value: value.clone(),
        cost: row.into(),
    });
    Ok(Json(UsageCosts {
        from: from.to_string(),
        to: to.to_string(),
        group,
        prices_as_of: prices::as_of(),
        total: (&total).into(),
        rows: rows.collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_days_asked_for_are_bounded() {
        let date = |text: &str| text.parse::<NaiveDate>().unwrap();
        let asked = |from: Option<&str>, to: Option<&str>| {
            let query = CostQuery {
                from: from.map(str::to_owned),
                to: to.map(str::to_owned),
                group: None,
            };
            days(&query, date("2026-03-31")).ok()
        };
        let range = |from, to| Some((date(from), date(to)));
        assert_eq!(asked(None, None), range("2026-03-02", "2026-03-31"));
        assert_eq!(asked(None, Some("2026-01-30")), range("2026-01-01", "2026-01-30"));
        assert_eq!(asked(Some("2026-03-31"), None), range("2026-03-31", "2026-03-31"));
        assert_eq!(asked(Some("2026-01-01"), None), range("2026-01-01", "2026-03-31"));
        assert_eq!(asked(Some("2025-12-31"), None), None, "91 days");
        assert_eq!(asked(Some("2026-04-01"), None), None, "after the last day");
        for wrong in ["", "today", "2026-02-30", "2026-03-01T00:00:00Z"] {
            assert_eq!(asked(Some(wrong), None), None, "{wrong}");
        }
    }

    #[test]
    fn the_amount_is_a_decimal_number_of_dollars() {
        for (nano, usd) in [
            (0, "0.000000000"),
            (3_285_000, "0.003285000"),
            (12_000_000_001, "12.000000001"),
        ] {
            let counts = Counts {
                cost_nano_usd: nano,
                ..Counts::default()
            };
            assert_eq!(UsageCost::from(&counts).cost_usd, usd);
        }
    }
}
