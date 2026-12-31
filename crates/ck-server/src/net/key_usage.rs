//! `GET /v1/key/usage`: a client key asks where it stands.
//!
//! The route has a guard of its own, because a key that is disabled or expired gets its answer
//! here while it opens nothing else. The answer comes from memory: no request is admitted, so
//! none is counted, charged or recorded. It names neither the key nor an account.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use chrono::{DateTime, SecondsFormat, Utc};
use ck_config::ClientKey;
use ck_data_control::select::{Candidate, Selection, SessionKeys};
use ck_data_control::{Denied, allowed, denied};
use ck_provider::candidate::{candidates, route_match};
use ck_provider::credential::Credential;
use ck_provider::quota_signals::Left;
use ck_provider::registry::dynamic::{OAuthAlias, Registry, global_aliases, is_api_key, provider_key};
use ck_quota::Standing;
use ck_quota::upstream::Windows;
use serde::Serialize;

use super::access::{authenticate, refusal};
use crate::http::{errors, respond};
use crate::inference::model_router::{self, Router as ModelRouter};
use crate::observability::api::current_clock;
use crate::realtime::api::can_select_live;
use crate::runtime::config_publication::RoutingSnapshot;
use crate::runtime::state::Runtime;

#[derive(Serialize)]
struct Usage {
    state: &'static str,
    #[serde(flatten)]
    counts: KeyCounts,
    expires_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    accounts: Option<Vec<Account>>,
}

/// The current period of a limited key. Unlimited keys have no count.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct KeyCounts {
    /// Token count and limit, or null unless limited by tokens.
    tokens: Option<TokenCount>,
    /// Estimated cost and limit, or null unless limited by cost.
    cost_usd: Option<CostCount>,
    /// When the count starts anew; null for never.
    resets_at: Option<String>,
}

/// Input and output tokens in this period.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct TokenCount {
    /// Tokens reported so far.
    used: u64,
    /// Tokens allowed.
    limit: u64,
}

/// US dollars with nine decimal places.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct CostCount {
    /// Recorded cost so far.
    used: String,
    /// Amount allowed.
    limit: String,
}

impl KeyCounts {
    pub(crate) fn of(standing: Option<Standing>) -> Self {
        use crate::observability::usage_costs::dollars;
        let tokens = standing.filter(|s| s.unit == ck_quota::Unit::Tokens);
        let cost = standing.filter(|s| s.unit == ck_quota::Unit::NanoUsd);
        Self {
            tokens: tokens.map(|s| TokenCount {
                used: s.used,
                limit: s.limit,
            }),
            cost_usd: cost.map(|s| CostCount {
                used: dollars(s.used),
                limit: dollars(s.limit),
            }),
            resets_at: standing.and_then(|s| s.resets_at.map(time)),
        }
    }
}

/// What the accounts of one provider have left. Their number stays out of the answer.
#[derive(Serialize)]
struct Account {
    provider: String,
    windows: Vec<Window>,
    observed_at: String,
}

#[derive(Serialize)]
struct Window {
    seconds: u64,
    remaining_percent: u8,
    resets_at: String,
}

pub(crate) fn routes() -> Router<Arc<Runtime>> {
    let refusals = Extension(Arc::new(Refusals::default()));
    Router::new().route("/v1/key/usage", get(usage).layer(refusals))
}

async fn usage(
    State(rt): State<Arc<Runtime>>,
    Extension(refusals): Extension<Arc<Refusals>>,
    req: Request,
) -> Response {
    let mut response = answer(&rt, &refusals, &req);
    let no_store = HeaderValue::from_static("no-store");
    response.headers_mut().insert(header::CACHE_CONTROL, no_store);
    response
}

fn answer(rt: &Runtime, refusals: &Refusals, req: &Request) -> Response {
    let snapshot = rt.routing_snapshot();
    let view = &snapshot.view;
    if !view.requires_key() {
        return errors::local(req, 404, "No client keys are configured");
    }
    let (from, now) = (network(current_clock().resolved_client_ip()), Instant::now());
    // Before the key is read: a right guess must look like a wrong one.
    if let Some(left) = refusals.held(from, now) {
        let mut response = errors::local(req, 429, "Too many refused keys from this address; try again later");
        let seconds = HeaderValue::from(left.as_secs_f64().ceil() as u64);
        response.headers_mut().insert(header::RETRY_AFTER, seconds);
        return response;
    }
    let known = |value: &[u8]| view.key(value).map(|_| ()).ok_or(Denied::Unknown);
    let query = req.uri().query().unwrap_or_default();
    let found = authenticate(Some(&known), req.headers(), query)
        .and_then(|caller| view.key(caller.principal.as_bytes()).ok_or(refusal(Denied::Unknown)));
    let key = match found {
        Ok(key) => key,
        Err(message) => {
            refusals.count(from, now);
            return errors::local(req, 401, message);
        }
    };
    let standing = rt.control.quota().standing(&key.id);
    let shows_accounts = view.config().show_account_quota();
    let body = Usage {
        state: state(key, standing, Utc::now()),
        counts: KeyCounts::of(standing),
        expires_at: key.expires_at.map(time),
        accounts: shows_accounts.then(|| accounts(rt, &snapshot, key)),
    };
    let body = serde_json::to_string(&body).expect("strings and numbers are JSON");
    respond::gin_json(200, body)
}

/// Whether a new request with `key` is served at `now`, and if not, why.
pub(crate) fn state(key: &ClientKey, standing: Option<Standing>, now: DateTime<Utc>) -> &'static str {
    match denied(key, now) {
        Some(Denied::Disabled) => "disabled",
        Some(_) => "expired",
        None if standing.is_some_and(|s| s.reached()) => "limit_reached",
        None => "ready",
    }
}

fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// What the signed-in accounts that can serve a request now have left, by provider.
fn accounts(rt: &Runtime, snapshot: &RoutingSnapshot, key: &ClientKey) -> Vec<Account> {
    let now = SystemTime::now();
    let config = snapshot.view.config();
    let registry = rt.registry_for(config, snapshot.epoch, &snapshot.credentials);
    let aliases = global_aliases(config);
    let serving = |c: &&Arc<Credential>| serves(rt, snapshot, &registry, &aliases, c, key);
    // Per provider the oldest report, and what each account has left of a window by its length.
    let mut providers: BTreeMap<String, (SystemTime, BTreeMap<u64, Vec<Left>>)> = BTreeMap::new();
    for credential in snapshot.credentials.iter().filter(serving) {
        let Some((observed_at, left)) = rt.executors.quota_left(credential, now) else {
            continue;
        };
        let (oldest, windows) = providers
            .entry(provider_key(credential))
            .or_insert_with(|| (observed_at, BTreeMap::new()));
        *oldest = observed_at.min(*oldest);
        for window in left {
            windows.entry(window.seconds).or_default().push(window);
        }
    }
    let window = |(seconds, left): (u64, Vec<Left>)| {
        Some(Window {
            seconds,
            remaining_percent: mean(&left),
            resets_at: time(left.iter().map(|window| window.resets_at).min()?),
        })
    };
    providers
        .into_iter()
        .map(|(provider, (observed_at, windows))| Account {
            provider,
            windows: windows.into_iter().filter_map(window).collect(),
            observed_at: time(observed_at.into()),
        })
        .collect()
}

/// The mean percent, rounded down. The small addition keeps a whole number that binary fractions
/// put just below itself, such as 100 - 0.55 * 100.
fn mean(left: &[Left]) -> u8 {
    let sum: f64 = left.iter().map(|window| window.percent).sum();
    (sum / left.len() as f64 + 1e-9).floor() as u8
}

/// Whether `credential` is a sign-in, not an API key, that the selection could choose now for
/// a model the key may request.
fn serves(
    rt: &Runtime,
    snapshot: &RoutingSnapshot,
    registry: &Registry,
    aliases: &HashMap<String, Vec<OAuthAlias>>,
    credential: &Arc<Credential>,
    key: &ClientKey,
) -> bool {
    let models = key.models.as_deref();
    if is_api_key(credential) || !rt.store().can_dispatch(credential) {
        return false;
    }
    let config = snapshot.view.config();
    let priced = |model: &str| !key.cost_limited() || rt.costs.priced(config, credential, model);
    let session = SessionKeys::default();
    let can_serve = |model, router: Option<&ModelRouter>| {
        let (route, targets) = route_match(registry, &snapshot.credentials, model, &config.load_balancers);
        let found = candidates(
            registry,
            aliases,
            std::slice::from_ref(credential),
            &route,
            targets.as_deref(),
            &snapshot.rules,
            &|_| Windows::default(),
        );
        let now = Instant::now();
        let selector = rt.control.selector();
        let found: Vec<&dyn Candidate> = found
            .iter()
            .filter(|c| {
                if router.is_none() && key.cost_limited() {
                    let (names, _) =
                        ck_provider::registry::dynamic::execution_models(aliases, credential, &c.route_model);
                    return names.iter().any(|name| priced(name));
                }
                router.is_none_or(|router| {
                    // The lookup has no request body to size against the target's context window.
                    !router
                        .ready_specs(registry, aliases, c, &route, 0, |state, alias| {
                            !priced(alias) || selector.blocked(*c, state, now)
                        })
                        .is_empty()
                })
            })
            .map(|c| c as &dyn Candidate)
            .collect();
        let selection = Selection {
            routing: router.map_or_else(|| &config.routing, |router| router.routing.as_ref()),
            route: &route,
            session: &session,
            lcp: None,
            exclude: &[],
        };
        selector.can_pick(selection, &found, now).is_ok()
    };
    if registry
        .client_models(&credential.id)
        .any(|model| allowed(models, model) && can_serve(model, None))
        || can_select_live(rt, snapshot, credential, key)
    {
        return true;
    }
    // Unrestricted keys keep counting only the account's own routes.
    if models.is_none() {
        return false;
    }
    let settings = model_router::settings(config);
    settings.routers().iter().any(|router| {
        allowed(models, &router.name)
            && settings
                .targets(router, registry)
                .any(|(model, _)| can_serve(model, Some(router)))
    })
}

const WINDOW: Duration = Duration::from_secs(60);
const MAX_REFUSED: u32 = 10;
const MAX_ADDRESSES: usize = 4096;

/// The refused lookups of each address within a minute of its first, so that nobody can try out
/// keys here. `None` stands for every client whose address is not known.
#[derive(Default)]
struct Refusals(Mutex<HashMap<Option<IpAddr>, (Instant, u32)>>);

impl Refusals {
    fn counted(&self) -> MutexGuard<'_, HashMap<Option<IpAddr>, (Instant, u32)>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How long `from` still gets no answer, once it had too many refusals.
    fn held(&self, from: Option<IpAddr>, now: Instant) -> Option<Duration> {
        let (since, refused) = *self.counted().get(&from)?;
        let left = (since + WINDOW).checked_duration_since(now)?;
        (refused >= MAX_REFUSED && !left.is_zero()).then_some(left)
    }

    fn count(&self, from: Option<IpAddr>, now: Instant) {
        let mut counted = self.counted();
        if counted.len() >= MAX_ADDRESSES && !counted.contains_key(&from) {
            counted.retain(|_, (since, _)| now.duration_since(*since) < WINDOW);
        }
        if counted.len() >= MAX_ADDRESSES && !counted.contains_key(&from) {
            // All of them are recent: the one whose minute ends first makes room.
            let first = counted.iter().min_by_key(|(_, (since, _))| *since);
            if let Some(first) = first.map(|(from, _)| *from) {
                counted.remove(&first);
            }
        }
        let entry = counted.entry(from).or_insert((now, 0));
        if now.duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        entry.1 += 1;
    }
}

/// Whom a refusal counts against. One IPv6 client commonly holds a whole /64.
fn network(address: &str) -> Option<IpAddr> {
    let address = address.parse::<IpAddr>().ok()?.to_canonical();
    Some(match address {
        IpAddr::V4(_) => address,
        IpAddr::V6(v6) => Ipv6Addr::from_bits(v6.to_bits() >> 64 << 64).into(),
    })
}

#[cfg(test)]
#[path = "key_usage_tests.rs"]
mod tests;
