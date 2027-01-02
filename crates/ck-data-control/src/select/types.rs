//! What goes into the selector and what comes out of it.

use ck_quota::upstream::HoldReason;

use super::*;

/// The candidate view the orchestration reads; ck-provider implements it
/// for `ProviderCandidate`. Every method reads precomputed fields.
pub trait Candidate: Member {
    /// The `routing.providers` / `load-balancers` selectors that name this candidate: its
    /// `api-keys` entry name (and, for a login file, its type and `type/file` forms).
    fn selector_names(&self) -> &[String];
    /// The account prefix, for `excludes_direct`.
    fn prefix(&self) -> &str;
    /// The rank of a candidate that `routing.providers.order` does not list.
    fn priority(&self) -> i64;
    fn disabled(&self) -> bool;
    /// The credential's own `request_retry`; `None` takes the global one.
    fn retry_limit(&self) -> Option<usize>;
    /// The resolved account cooling switch.
    fn cooling_disabled(&self) -> bool;
    /// The credential revision; a result or acceptance for an older one is ignored.
    fn revision(&self) -> u64;
}

/// A classified failure; ck-provider builds it. The account's cooling switch is not here: it
/// comes from the candidate.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Failure {
    pub status: u16,
    pub go_status: u16,
    pub retry_after: Option<Duration>,
    pub text: String,
    pub model_support: bool,
    pub cloudflare: bool,
    pub invalid_grant: bool,
    pub credential_scoped: bool,
    pub quota_exhausted: bool,
    /// The upstream suspended the account for breaking its terms of service.
    pub terms_violation: bool,
    pub action: Action,
}

/// One attempt's result.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Success,
    Failure(Failure),
    /// A failure that must not change availability (compact request faults, a missing
    /// count_tokens endpoint).
    Neutral(Failure),
    /// The client went away before the response finished.
    Cancelled,
}

/// The `Failure -> Observed` mapping: every flag carries over, and
/// `cooling_disabled` is the candidate's resolved switch.
pub fn observed(outcome: &Outcome, cooling_disabled: bool) -> Observed {
    match outcome {
        Outcome::Success => Observed::Success,
        Outcome::Neutral(_) | Outcome::Cancelled => Observed::Neutral,
        Outcome::Failure(f) => Observed::Failure(Failed {
            status: f.status,
            go_status: f.go_status,
            retry_after: f.retry_after,
            text: f.text.clone(),
            model_support: f.model_support,
            cloudflare: f.cloudflare,
            invalid_grant: f.invalid_grant,
            credential_scoped: f.credential_scoped,
            quota_exhausted: f.quota_exhausted,
            action: f.action,
            cooling_disabled,
        }),
    }
}

/// Why nothing was picked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// No candidate is ready. `retry_after` is set when candidates exist but are all
    /// blocked (`auth_unavailable`); unset means none is eligible (`auth_not_found`).
    Unavailable {
        retry_after: Option<Duration>,
        cause: Option<String>,
    },
    /// Every eligible candidate is quota-cooling for this model.
    Cooldown { wait: Duration, cause: Option<String> },
    /// Every eligible candidate is held for the same refusal.
    Held { reason: HoldReason, cause: String },
}

impl From<ck_quota::upstream::Unavailable> for AcquireError {
    fn from(u: ck_quota::upstream::Unavailable) -> Self {
        match u.cause {
            cause if u.cooldown => Self::Cooldown {
                wait: u.wait.unwrap_or_default(),
                cause,
            },
            Some(cause) if let Some(reason) = u.held => Self::Held { reason, cause },
            cause => Self::Unavailable {
                retry_after: u.wait,
                cause,
            },
        }
    }
}

/// The route of a request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteMatch {
    /// The route model: the requested model, thinking suffix kept, account prefix included.
    pub model: String,
    /// Provider keys that may serve it, in preference order.
    pub providers: Vec<String>,
    /// A `load-balancers` route: its targets' entry names, left to right.
    pub load_balancer: Option<Vec<String>>,
    pub retry_round: usize,
}

/// The request's explicit session. `subagent` is ck-provider's
/// `is_subagent_session(session, parent)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionKeys {
    /// The hashed scope of the client key; empty for an anonymous caller.
    pub caller: String,
    pub session: Option<String>,
    pub parent: Option<String>,
    pub fork: bool,
    pub subagent: bool,
}

/// What [`Selector::pick`] reads about the request.
#[derive(Clone, Copy)]
pub struct Selection<'a> {
    /// The `routing` of the configuration the request was served from: exclusions, order,
    /// strategy, retries, affinity settings and cooling rules stay those of the request's
    /// version when a later publication changes them.
    pub routing: &'a Routing,
    pub route: &'a RouteMatch,
    pub session: &'a SessionKeys,
    /// The LCP contract of a request without an explicit session.
    pub lcp: Option<&'a lcp::Request>,
    /// Credential ids already tried in this request.
    pub exclude: &'a [String],
}

/// What selection reads about one request, kept for its attempts' results (the
/// request's configuration, its `RouteMatch`, `SessionKeys` and LCP contract): a result
/// written after the handler moved on still names the request's bindings and policy.
#[derive(Clone)]
pub struct Routed {
    /// The request’s pinned routing policy, including any router provider scope.
    pub routing: Arc<Routing>,
    pub route: RouteMatch,
    pub session: SessionKeys,
    pub lcp: Option<lcp::Request>,
}

impl Routed {
    /// The selection of this request with `exclude` tried.
    pub fn selection<'a>(&'a self, exclude: &'a [String]) -> Selection<'a> {
        Selection {
            routing: &self.routing,
            route: &self.route,
            session: &self.session,
            lcp: self.lcp.as_ref(),
            exclude,
        }
    }
}

/// How the candidate was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// A live binding was kept.
    Sticky,
    /// A binding existed but its credential is not available: a fresh pick replaced it.
    Rebind,
    Fresh,
}

/// A picked candidate and the stamps its results answer with.
#[derive(Debug, Clone, PartialEq)]
pub struct Picked {
    /// Index into the candidates passed to [`Selector::pick`].
    pub index: usize,
    pub pick: Pick,
    pub id: String,
    /// The cooldown-key model (`Member::model`).
    pub model: String,
    pub revision: u64,
    /// The generation of the probe the pick reserved.
    pub generation: u32,
    /// When it was sent, in ck-quota's dispatch order.
    pub seq: u64,
    pub lcp: Option<lcp::Match>,
}
