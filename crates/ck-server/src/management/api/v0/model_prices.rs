//! The prices of the models registered for service now.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::extract::State;
use axum::response::Json;
use ck_config::model_prices::format_rate;
use ck_provider::credential::Source;
use ck_provider::credentials::key_group_locations;
use ck_provider::registry::dynamic::{self, Suspension};
use ck_provider::thinking::split_suffix;
use serde::Serialize;
use utoipa::ToSchema;

use super::config_page::{PageQuery, linked_page};
use super::{Errors, Link};
use crate::management::api::Management;
use crate::management::api::admin::{AdminError, extract::AdminQuery};
use crate::observability::model_prices::Origin;

/// Source of the list prices in use.
#[derive(Serialize, ToSchema)]
pub(crate) struct PriceListStatus {
    /// Active path or URL, or `built_in` when only the built-in list is in use.
    source: String,
    /// Date of the active list, `YYYY-MM-DD`.
    as_of: String,
    /// When a refreshed list was accepted, or null if none was accepted.
    updated_at: Option<String>,
    /// The last refresh error, or null.
    error: Option<&'static str>,
}

/// Prices in US dollars per million tokens, as decimal strings.
#[derive(Serialize, ToSchema)]
pub(crate) struct ModelPrice {
    /// Uncached input rate.
    input: String,
    /// Output rate.
    output: String,
    /// Input rate for tokens read from cache.
    cache_read: String,
    /// Input rate for tokens written to cache.
    cache_write: String,
}

impl From<[u64; 4]> for ModelPrice {
    fn from(rates: [u64; 4]) -> Self {
        let [input, output, cache_read, cache_write] = rates.map(format_rate);
        Self {
            input,
            output,
            cache_read,
            cache_write,
        }
    }
}

/// List rates in US dollars per million tokens, as decimal strings or null for unnamed rates.
#[derive(Serialize, ToSchema)]
pub(crate) struct ListModelPrice {
    /// Listed uncached input rate, or null if not listed.
    #[schema(required = true)]
    input: Option<String>,
    /// Listed output rate, or null if not listed.
    #[schema(required = true)]
    output: Option<String>,
    /// Listed input rate for tokens read from cache, or null if not listed.
    #[schema(required = true)]
    cache_read: Option<String>,
    /// Listed input rate for tokens written to cache, or null if not listed.
    #[schema(required = true)]
    cache_write: Option<String>,
}

impl From<[Option<u64>; 4]> for ListModelPrice {
    fn from(rates: [Option<u64>; 4]) -> Self {
        let [input, output, cache_read, cache_write] = rates.map(|rate| rate.map(format_rate));
        Self {
            input,
            output,
            cache_read,
            cache_write,
        }
    }
}

/// Highest layer that supplied a rate. A multiplier alone does not change the origin.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PriceOrigin {
    KeyGroup,
    Model,
    List,
    BuiltIn,
}

impl From<Origin> for PriceOrigin {
    fn from(origin: Origin) -> Self {
        match origin {
            Origin::KeyGroup => Self::KeyGroup,
            Origin::Model => Self::Model,
            Origin::List => Self::List,
            Origin::BuiltIn => Self::BuiltIn,
        }
    }
}

/// The base-tier price of one upstream model for a provider or key group.
#[derive(Serialize, ToSchema)]
pub(crate) struct ModelPriceRow {
    /// Provider that serves the model.
    provider: String,
    /// Provider resource id, or null for models served without a configured key group.
    key_group: Option<String>,
    /// Upstream model name, before public aliases and prefixes.
    model: String,
    /// Effective rates, or null when neither input nor output has a rate.
    price: Option<ModelPrice>,
    /// Highest layer that supplied a rate, or null when unpriced.
    origin: Option<PriceOrigin>,
    /// List rates before overrides, the multiplier, or fallbacks. Null if neither input nor output is listed.
    default: Option<ListModelPrice>,
    /// Configured group multiplier as a decimal string, or null when unset.
    multiplier: Option<String>,
}

/// The models available now and the status of the refreshed price list.
#[derive(Serialize, ToSchema)]
pub(crate) struct ModelPrices {
    /// Active list and refresh status.
    list: PriceListStatus,
    /// Models and prices, ordered by provider, key group and upstream model name.
    models: Vec<ModelPriceRow>,
    /// `next`: the following page, while there is one.
    links: Vec<Link>,
}

type RowKey<'a> = (String, Option<&'a str>, String, Option<(&'static str, usize)>);

/// Model prices
///
/// Base-tier rates for upstream models currently served, including configured overrides.
/// Price overrides ignore case. `*` matches any run of text, including `/`.
/// Consecutive `*` act as one. Each override list rejects duplicate patterns, ignoring case.
#[utoipa::path(
    get,
    path = "/admin/v0/model-prices",
    operation_id = "listModelPrices",
    tag = "usage",
    params(PageQuery),
    responses(
        (status = 200, description = "The price list status and model prices.", body = ModelPrices,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
    ),
)]
pub(super) async fn list_model_prices(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<PageQuery>,
) -> Result<Json<ModelPrices>, AdminError> {
    let snapshot = state.rt.routing_snapshot();
    let config = snapshot.view.config();
    let registry = state.rt.registry_for(config, snapshot.epoch, &snapshot.credentials);
    let suspension = state.rt.suspensions(config, &snapshot.credentials);
    let aliases = dynamic::global_aliases(config);
    let locations = key_group_locations(config);
    let mut keys = BTreeSet::new();
    for c in snapshot.credentials.iter().filter(|c| !c.disabled) {
        let provider = dynamic::provider_key(c);
        let at = if matches!(c.source, Source::Config { .. }) {
            locations.get(&c.id)
        } else {
            None
        };
        let id = at.and_then(|at| config.provider_group_id(at.family, at.group));
        let group = at.map(|at| (at.family, at.group));
        for model in registry
            .client_models(&c.id)
            .filter(|model| !matches!(suspension(&c.id, model), Suspension::Other { .. }))
        {
            let (upstream, _) = dynamic::execution_models(&aliases, c, model);
            for model in upstream {
                keys.insert((provider.clone(), id, split_suffix(&model).0.to_owned(), group));
            }
        }
    }
    let marker = |(provider, id, model, _): &RowKey<'_>| {
        serde_json::to_string(&(provider, id, model)).expect("tuple of strings")
    };
    let (models, links) = linked_page(&state, keys.into_iter().collect(), &query, "model-prices", marker)?;
    let list = state.rt.costs.with_prices(config, Clone::clone);
    let models = models
        .into_iter()
        .map(|(provider, key_group, model, at)| {
            let group = at.and_then(|(family, index)| config.model_prices.group(family, index));
            let quote = list.resolve(&provider, &model, 0, &config.model_prices.models, group);
            ModelPriceRow {
                provider,
                key_group: key_group.map(str::to_owned),
                model,
                price: quote.price.map(Into::into),
                origin: quote.origin.map(Into::into),
                default: quote.default.map(Into::into),
                multiplier: group.and_then(|g| g.multiplier).map(|n| n.to_string()),
            }
        })
        .collect();
    let list = PriceListStatus {
        source: list.source().to_owned(),
        as_of: list.as_of(),
        updated_at: list.updated_at(),
        error: list.error,
    };
    Ok(Json(ModelPrices { list, models, links }))
}
