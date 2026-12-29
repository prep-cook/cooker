//! What the requests used, and what the same tokens cost at the prices that applied at settlement, by day,
//! client-facing model, client key and provider. Every attempt that reports usage counts,
//! whether or not its key has a limit; nobody is charged from here.
//!
//! Counting only touches memory, and only [`Counted`], which holds what was counted since a save
//! or a report last took it away whole. So a request waits at most for the counts of other
//! requests and for that one move, never while days are added up, copied or saved.
//!
//! The first count after a save starts one task, which saves the changed days [`SAVE_AFTER`]
//! later with all that was counted meanwhile, and goes on while more is counted or a save fails.
//! [`Costs::finish`] saves the rest at a stop; a crash loses what was counted since the last save.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use anyhow::Context as _;
use chrono::{Days, NaiveDate};
use ck_config::Config;
use ck_model_catalog::metadata::prices::Tokens;
use ck_provider::credential::Credential;
use ck_provider::thinking::split_suffix;
use ck_provider::usage_snapshot::CanonicalUsage;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::model_prices::{self, PriceList};
use super::usage_record::identity::executor_identity;
use crate::store::config_store::ConfigStore;

/// Longer than between two saves of the key counts, as every save rewrites the whole database
/// and these counts hold nobody up.
const SAVE_AFTER: Duration = Duration::from_secs(60);
/// Days older than this are neither kept nor shown.
const KEEP_DAYS: Days = Days::new(90);
/// The distinct models of one day; a further one is counted as [`OTHER`].
const MAX_MODELS: usize = 500;
const OTHER: &str = "other";

pub(crate) fn dollars(nano: u64) -> String {
    const NANO: u64 = 1_000_000_000;
    format!("{}.{:09}", nano / NANO, nano % NANO)
}

/// One report of an attempt, and its scope when it is not the attempt's own.
pub(crate) type Report<'u> = (Option<&'u str>, &'u CanonicalUsage);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Counts {
    /// Attempts that reported usage.
    pub requests: u64,
    /// The two cached parts included.
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub cost_nano_usd: u64,
    /// Tokens of reports whose model has no known price.
    pub unpriced_tokens: u64,
}

impl Counts {
    pub(crate) fn add(&mut self, other: &Counts) {
        for (sum, count) in [
            (&mut self.requests, other.requests),
            (&mut self.input_tokens, other.input_tokens),
            (&mut self.cached_input_tokens, other.cached_input_tokens),
            (&mut self.cache_write_tokens, other.cache_write_tokens),
            (&mut self.output_tokens, other.output_tokens),
            (&mut self.cost_nano_usd, other.cost_nano_usd),
            (&mut self.unpriced_tokens, other.unpriced_tokens),
        ] {
            *sum = sum.saturating_add(count);
        }
    }

    /// The tokens of one report and their cost by `price`, as no request yet.
    fn of(report: &CanonicalUsage, price: impl FnOnce(Tokens) -> Option<u64>) -> Counts {
        let input = report.input_tokens.unwrap_or(0);
        // What only the total counts is output, so the sum is what a key with a limit is charged.
        let only_in_total = report.total_tokens.unwrap_or(0).saturating_sub(input);
        let tokens = Tokens {
            input,
            cached_input: report.cache_read_tokens.unwrap_or(0),
            cache_write: report.cache_write_tokens.unwrap_or(0),
            output: report.output_tokens.unwrap_or(0).max(only_in_total),
        };
        let cost = price(tokens);
        Counts {
            requests: 0,
            input_tokens: tokens.input,
            cached_input_tokens: tokens.cached_input,
            cache_write_tokens: tokens.cache_write,
            output_tokens: tokens.output,
            cost_nano_usd: cost.unwrap_or(0),
            unpriced_tokens: cost.map_or(tokens.input.saturating_add(tokens.output), |_| 0),
        }
    }
}

/// Counts by model, client key and provider.
type Day = BTreeMap<String, BTreeMap<String, BTreeMap<String, Counts>>>;

/// Adds `counts` to their entry of `day`.
fn add_to(day: &mut Day, model: &str, client_key: &str, provider: &str, counts: &Counts) {
    let own = day.len() - usize::from(day.contains_key(OTHER));
    let known = own < MAX_MODELS || day.contains_key(model);
    let keys = slot(day, if known { model } else { OTHER });
    slot(slot(keys, client_key), provider).add(counts);
}

/// The first day that is not too old.
fn oldest_day() -> NaiveDate {
    chrono::Local::now().date_naive() - KEEP_DAYS
}

/// What the rows of a report stand for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Group {
    Day,
    ClientKey,
    Provider,
    Model,
}

#[cfg(test)]
type TestPrice = fn(&str, &str, Tokens) -> Option<u64>;

pub(crate) struct Costs {
    store: Arc<ConfigStore>,
    pub(crate) list: RwLock<PriceList>,
    #[cfg(test)]
    pub(crate) price: Option<TestPrice>,
    /// No request takes this lock. It is taken before that of `counted`.
    kept: Mutex<Kept>,
    counted: Mutex<Counted>,
    stop: CancellationToken,
    saver: TaskTracker,
}

/// The days as they were when `Counted` was last moved here.
struct Kept {
    days: BTreeMap<NaiveDate, Day>,
    /// The days with counts that are not saved.
    changed: BTreeSet<NaiveDate>,
}

/// What was counted since.
#[derive(Default)]
struct Counted {
    days: BTreeMap<NaiveDate, Day>,
    /// Whether the saving task runs.
    saving: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A final marker or a service tier alone reports no usage. Explicit zero counts do.
fn has_usage(report: &CanonicalUsage) -> bool {
    report.input_tokens.is_some()
        || report.output_tokens.is_some()
        || report.total_tokens.is_some()
        || report.input_uncached_tokens.is_some()
        || report.cache_read_tokens.is_some()
        || report.cache_write_tokens.is_some()
        || report.cache_write_5m_tokens.is_some()
        || report.cache_write_1h_tokens.is_some()
        || report.cache_write_30m_tokens.is_some()
        || report.cache_write_12h_tokens.is_some()
        || report.reasoning_tokens.is_some()
        || !report.dimensions.is_empty()
}

/// The model whose prices apply to a report: a tool's tokens are those of its own model.
fn priced_model<'m>(scope: Option<&'m str>, upstream_model: &'m str) -> &'m str {
    let tool = scope.and_then(|scope| scope.strip_prefix("tool:"));
    split_suffix(tool.unwrap_or(upstream_model)).0
}

/// The entry of `key`, which is copied only for a new one.
fn slot<'m, V: Default>(map: &'m mut BTreeMap<String, V>, key: &str) -> &'m mut V {
    if !map.contains_key(key) {
        map.insert(key.to_owned(), V::default());
    }
    map.get_mut(key).expect("present or just inserted")
}

impl Costs {
    pub(crate) fn with_prices<T>(&self, config: &Config, read: impl FnOnce(&PriceList) -> T) -> T {
        // An installed configuration can reach settlement before the updater is notified.
        if config
            .document
            .get("models")
            .and_then(|models| models.get("prices"))
            .and_then(serde_yaml_ng::Value::as_str)
            == Some("off")
        {
            return read(&PriceList::default());
        }
        read(&self.list.read().unwrap_or_else(PoisonError::into_inner))
    }

    fn short_request_price(&self, config: &Config, credential: &Credential, model: &str) -> model_prices::Resolved {
        let (provider, _) = executor_identity(credential);
        self.with_prices(config, |list| {
            list.resolve(
                &provider,
                priced_model(None, model),
                0,
                &config.model_prices.models,
                credential.group_prices.as_deref(),
            )
        })
    }

    /// Admission needs both rates, even when one token kind is free.
    pub(crate) fn priced(&self, config: &Config, credential: &Credential, model: &str) -> bool {
        self.short_request_price(config, credential, model).both
    }

    /// Compare models at one uncached input and one output token without rounding.
    pub(crate) fn unit_price(&self, config: &Config, credential: &Credential, model: &str) -> Option<u128> {
        let price = self.short_request_price(config, credential, model);
        let [input, output, ..] = price.price?;
        price.both.then_some(u128::from(input) + u128::from(output))
    }

    /// Goes on from the days saved in `store` that are not too old.
    pub(crate) fn load(store: Arc<ConfigStore>) -> anyhow::Result<Arc<Self>> {
        let mut days = (store.usage_days().iter())
            .map(|(day, record)| Ok((day.parse::<NaiveDate>()?, serde_json::from_str::<Day>(record)?)))
            .collect::<anyhow::Result<BTreeMap<_, _>>>()
            .context("load what the requests cost")?;
        let oldest = oldest_day();
        days.retain(|day, _| *day >= oldest);
        Ok(Arc::new(Self {
            store,
            list: RwLock::default(),
            #[cfg(test)]
            price: None,
            kept: Mutex::new(Kept {
                days,
                changed: BTreeSet::new(),
            }),
            counted: Mutex::default(),
            stop: CancellationToken::new(),
            saver: TaskTracker::new(),
        }))
    }

    /// All days that are not too old, with everything counted so far.
    fn kept(&self) -> MutexGuard<'_, Kept> {
        let mut kept = lock(&self.kept);
        let counted = std::mem::take(&mut lock(&self.counted).days);
        for (date, models) in counted {
            let day = kept.days.entry(date).or_default();
            for (model, keys) in &models {
                for (client_key, providers) in keys {
                    for (provider, counts) in providers {
                        add_to(day, model, client_key, provider, counts);
                    }
                }
            }
            kept.changed.insert(date);
        }
        let oldest = oldest_day();
        kept.days.retain(|day, _| *day >= oldest);
        kept
    }

    /// Counts one finished attempt by its `reports`, today; nothing without a report.
    /// `upstream_model` is the one the attempt sent, `model` the one the client asked for. Call
    /// inside a Tokio runtime.
    pub(crate) fn attempt(
        self: &Arc<Self>,
        config: &Config,
        credential: &Credential,
        upstream_model: &str,
        client_key: Option<&str>,
        model: &str,
        reports: &[Report<'_>],
    ) -> u64 {
        if !reports.iter().any(|(_, report)| has_usage(report)) {
            return 0;
        }
        let mut counts = Counts::default();
        self.with_prices(config, |list| {
            for &report in reports {
                counts.add(&self.quote(config, list, credential, upstream_model, report));
            }
        });
        self.record(credential, client_key, model, counts);
        counts.cost_nano_usd
    }

    /// Price one report when it settles. A live session can settle several responses before closing.
    pub(crate) fn quote(
        &self,
        config: &Config,
        list: &PriceList,
        credential: &Credential,
        upstream_model: &str,
        (scope, report): Report<'_>,
    ) -> Counts {
        let (provider, _) = executor_identity(credential);
        let group = credential.group_prices.as_deref();
        let priced = priced_model(scope, upstream_model);
        Counts::of(report, |tokens| {
            #[cfg(test)]
            if let Some(price) = self.price {
                return price(&provider, priced, tokens);
            }
            let resolved = list.resolve(&provider, priced, tokens.input, &config.model_prices.models, group);
            resolved.price.map(|price| model_prices::cost(price, tokens))
        })
    }

    pub(crate) fn record(
        self: &Arc<Self>,
        credential: &Credential,
        client_key: Option<&str>,
        model: &str,
        mut counts: Counts,
    ) {
        let (provider, _) = executor_identity(credential);
        counts.requests = 1;
        let today = chrono::Local::now().date_naive();
        // The thinking suffix is an option of the request, not another model.
        self.count(
            today,
            split_suffix(model).0,
            client_key.unwrap_or_default(),
            &provider,
            &counts,
        );
    }

    pub(crate) fn count(
        self: &Arc<Self>,
        today: NaiveDate,
        model: &str,
        client_key: &str,
        provider: &str,
        counts: &Counts,
    ) {
        let mut counted = lock(&self.counted);
        let day = counted.days.entry(today).or_default();
        add_to(day, model, client_key, provider, counts);
        let saving = std::mem::replace(&mut counted.saving, true);
        drop(counted);
        if !saving {
            self.start_saving();
        }
    }

    /// The task keeps no share of the database while it waits.
    fn start_saving(self: &Arc<Self>) {
        let (costs, stop) = (Arc::downgrade(self), self.stop.clone());
        self.saver.spawn(async move {
            while stop.run_until_cancelled(tokio::time::sleep(SAVE_AFTER)).await.is_some() {
                let Some(costs) = costs.upgrade() else { return };
                let more = tokio::task::spawn_blocking(move || costs.save_round()).await;
                if !more.unwrap_or(true) {
                    return;
                }
            }
        });
    }

    /// One save of the saving task. Whether it has to save again.
    fn save_round(&self) -> bool {
        if let Err(error) = self.save() {
            tracing::warn!(error = %format_args!("{error:#}"), "failed to save what the requests cost; trying again");
        }
        let kept = lock(&self.kept);
        let mut counted = lock(&self.counted);
        // A report may have moved new counts away since the save.
        counted.saving = !(kept.changed.is_empty() && counted.days.is_empty());
        counted.saving
    }

    /// Saves the changed days, and deletes the saved ones that are too old.
    fn save(&self) -> anyhow::Result<()> {
        let mut kept = self.kept();
        let changed = std::mem::take(&mut kept.changed);
        if changed.is_empty() {
            return Ok(());
        }
        let records = (kept.days.iter().filter(|(day, _)| changed.contains(*day)))
            .map(|(day, counts)| Ok((day.to_string(), Arc::from(serde_json::to_string(counts)?))))
            .collect::<anyhow::Result<BTreeMap<_, _>>>();
        drop(kept);
        let saved = records.and_then(|records| self.store.save_usage_days(records, &oldest_day().to_string()));
        if saved.is_err() {
            lock(&self.kept).changed.extend(changed);
        }
        saved
    }

    /// The last step, once every attempt ended: waits for a running save and saves the rest.
    pub(crate) async fn finish(self: &Arc<Self>) -> anyhow::Result<()> {
        self.stop.cancel();
        self.saver.close();
        self.saver.wait().await;
        let costs = self.clone();
        tokio::task::spawn_blocking(move || costs.save())
            .await?
            .context("save what the requests cost")
    }

    /// The counts of `days`, added up by `group`.
    pub(crate) fn report(&self, days: RangeInclusive<NaiveDate>, group: Group) -> BTreeMap<String, Counts> {
        let kept = self.kept();
        let mut rows = BTreeMap::new();
        for (date, day) in kept.days.range(days) {
            let date = date.to_string();
            for (model, keys) in day {
                for (client_key, providers) in keys {
                    for (provider, counts) in providers {
                        let row = match group {
                            Group::Day => &date,
                            Group::ClientKey => client_key,
                            Group::Provider => provider,
                            Group::Model => model,
                        };
                        slot::<Counts>(&mut rows, row).add(counts);
                    }
                }
            }
        }
        rows
    }
}

#[cfg(test)]
mod tests;
