//! The registry of clients and their models.

use std::collections::HashSet;

use super::models::{probed_models, register};
use super::*;

pub(super) struct Registration {
    pub(super) id: String,
    pub(super) info: Arc<Spec>,
    /// Provider registration counts, in first-registration order.
    pub(super) providers: Vec<(String, usize)>,
    by_provider: HashMap<String, Arc<Spec>>,
    /// Credentials that registered this model.
    pub(super) clients: Vec<String>,
}

/// A credential's current state for one model, as Go projects it into the registry
/// (`ClientModelProjection`): quota cooling keeps a model listed, other suspensions
/// (auth failures, unsupported models, credential-wide quota) hide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Suspension {
    None,
    /// Suspended with reason `quota` (a 429 on this model).
    Quota,
    /// Suspended for any other reason; `quota_exceeded` when the state is also marked
    /// quota-exceeded (Cloudflare challenges).
    Other {
        quota_exceeded: bool,
    },
}

/// Go's listing rule over the registering credentials' states
/// (`modelRegistrationAvailability`, `GetAvailableModelsByProvider`): listed while any
/// credential is usable, or when every unusable one is only quota-cooling.
fn listable(states: impl Iterator<Item = Suspension>) -> bool {
    let (mut count, mut expired, mut cooling, mut other, mut quota_and_other) = (0i64, 0i64, 0i64, 0i64, 0i64);
    for state in states {
        count += 1;
        match state {
            Suspension::None => {}
            Suspension::Quota => {
                expired += 1;
                cooling += 1;
            }
            Suspension::Other { quota_exceeded } => {
                other += 1;
                if quota_exceeded {
                    expired += 1;
                    quota_and_other += 1;
                }
            }
        }
    }
    let effective = count - expired - other + quota_and_other;
    effective > 0 || (count > 0 && (expired > 0 || cooling > 0) && other == 0)
}

pub(super) struct Client {
    pub(super) provider: String,
    pub(super) models: HashMap<String, Arc<Spec>>,
    execution: HashMap<(String, String), Arc<Spec>>,
}

/// A snapshot of every credential's registrations.
#[derive(Default)]
pub struct Registry {
    pub(super) models: Vec<Registration>,
    pub(super) index: HashMap<String, usize>,
    pub(super) clients: HashMap<String, Client>,
    discovered_aliases: HashMap<String, String>,
}

impl Registry {
    pub fn build(cfg: &Config, credentials: &[Arc<Credential>]) -> Self {
        Self::with_catalogs(cfg, credentials, &crate::copilot::Catalogs::default())
    }

    pub fn with_catalogs(cfg: &Config, credentials: &[Arc<Credential>], catalogs: &crate::copilot::Catalogs) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let aliases = global_aliases(cfg);
        let mut registry = Self::default();
        for c in credentials {
            let answer = probed_models(c);
            let models = register(
                cfg,
                &aliases,
                c,
                now,
                catalogs,
                &excluded_for(cfg, c),
                answer.as_deref(),
            );
            if !models.is_empty() {
                registry.register(&c.id, &provider_key(c), models);
                if openai_compat(c) {
                    registry.register_compat_execution(c, now);
                }
                if let Some(answer) = answer.filter(|a| a.provider == "xai" && !is_api_key(c)) {
                    registry.register_discovered_aliases(c, &answer);
                }
            }
        }
        registry.drop_shadowed_aliases(cfg, credentials, &aliases);
        registry
    }

    fn register_discovered_aliases(&mut self, c: &Credential, answer: &ProbedModels) {
        let prefix = credential_prefix(c);
        for (alias, id) in &answer.aliases {
            if self.xai_source(c, id) {
                self.discovered_aliases
                    .entry(alias.clone())
                    .or_insert_with(|| id.clone());
            }
            if !prefix.is_empty() {
                let route = format!("{prefix}/{id}");
                if self.xai_source(c, &route) {
                    self.discovered_aliases
                        .entry(format!("{prefix}/{alias}").go_lower())
                        .or_insert(route);
                }
            }
        }
    }

    fn drop_shadowed_aliases(
        &mut self,
        cfg: &Config,
        credentials: &[Arc<Credential>],
        aliases: &HashMap<String, Vec<OAuthAlias>>,
    ) {
        if self.discovered_aliases.is_empty() {
            return;
        }
        // Reserve public names and operator names even when their targets are unavailable.
        let mut reserved: HashSet<_> = self.index.keys().map(|id| id.go_lower()).collect();
        reserved.extend(cfg.load_balancers.iter().map(|lb| lb.name.go_lower()));
        reserved.extend(cfg.model_routers().map(|router| router.name().go_lower()));
        reserved.extend(aliases.values().flatten().map(|entry| entry.alias.go_lower()));
        for c in credentials.iter().filter(|c| !c.disabled) {
            let prefix = credential_prefix(c);
            for entry in oauth_aliases_for(aliases, c) {
                if !prefix.is_empty() {
                    reserved.insert(format!("{prefix}/{}", entry.alias).go_lower());
                }
                reserved.insert(entry.alias.go_lower());
            }
        }
        self.discovered_aliases.retain(|alias, _| !reserved.contains(alias));
    }

    /// The registered route of a provider alias, without any request thinking suffix.
    pub fn discovered_alias(&self, requested: &str) -> Option<&str> {
        if self.discovered_aliases.is_empty() {
            return None;
        }
        let base = canonical_model(requested);
        let target = self.discovered_aliases.get(&base.go_lower())?;
        (base == requested.trim() || self.providers(requested.trim()).is_empty()).then_some(target.as_str())
    }

    /// A discovered alias can only reach a sign-in's own registration of the ID.
    pub(crate) fn xai_source(&self, c: &Credential, route: &str) -> bool {
        c.provider == "xai"
            && !is_api_key(c)
            && self
                .clients
                .get(&c.id)
                .and_then(|client| client.models.get(route))
                .is_some_and(|spec| {
                    spec.metadata_model_id.is_empty() || spec.metadata_model_id == strip_prefix(route, c)
                })
    }

    /// Go `RegisterClient` for a client not yet registered: duplicate IDs keep the
    /// first definition. `provider` is the lowercased provider key.
    pub fn register(&mut self, client: &str, provider: &str, models: Vec<Spec>) {
        let mut infos = HashMap::new();
        for model in models {
            if model.id.is_empty() || infos.contains_key(&model.id) {
                continue;
            }
            let info = Arc::new(model);
            infos.insert(info.id.clone(), info.clone());
            match self.index.get(&info.id) {
                Some(&i) => {
                    let reg = &mut self.models[i];
                    // Go keeps the latest registration's info, with `SupportsWebSearch`
                    // set when any registering credential (of that provider) has it.
                    let with_search = |seen: bool| {
                        if !seen || info.supports_web_search {
                            return info.clone();
                        }
                        let mut spec = (*info).clone();
                        spec.supports_web_search = true;
                        Arc::new(spec)
                    };
                    reg.info = with_search(reg.info.supports_web_search);
                    match reg.providers.iter_mut().find(|(p, _)| p == provider) {
                        Some((_, n)) => *n += 1,
                        None => reg.providers.push((provider.to_owned(), 1)),
                    }
                    let seen = reg.by_provider.get(provider).is_some_and(|s| s.supports_web_search);
                    reg.by_provider.insert(provider.to_owned(), with_search(seen));
                    reg.clients.push(client.to_owned());
                }
                None => {
                    self.index.insert(info.id.clone(), self.models.len());
                    self.models.push(Registration {
                        id: info.id.clone(),
                        info: info.clone(),
                        providers: vec![(provider.to_owned(), 1)],
                        by_provider: HashMap::from([(provider.to_owned(), info)]),
                        clients: vec![client.to_owned()],
                    });
                }
            }
        }
        self.clients.insert(
            client.to_owned(),
            Client {
                provider: provider.to_owned(),
                models: infos,
                execution: HashMap::new(),
            },
        );
    }

    fn register_compat_execution(&mut self, credential: &Credential, now: i64) {
        let configured = config_models(credential);
        let owned = credential.attributes.get("compat_name").map_or("", String::as_str);
        let Some(client) = self.clients.get_mut(&credential.id) else {
            return;
        };
        for model in &configured {
            let Some(spec) = compat_models(std::slice::from_ref(model), owned, now).pop() else {
                continue;
            };
            let key = (
                canonical_model(&spec.id).go_lower(),
                canonical_model(&spec.metadata_model_id).to_owned(),
            );
            client.execution.entry(key).or_insert_with(|| Arc::new(spec));
        }
    }

    /// The capability of this alias member, not the first catalog row sharing its public name.
    pub fn execution_model(&self, credential: &Credential, requested: &str, wire: &str) -> Option<Arc<Spec>> {
        let client = self.clients.get(&credential.id)?;
        if openai_compat(credential) {
            // A live credential can change its alias pool without changing its ID.
            // The public alias folds; the upstream model spelling is sent verbatim.
            let key = (
                canonical_model(strip_prefix(requested, credential)).go_lower(),
                canonical_model(wire).to_owned(),
            );
            return client.execution.get(&key).cloned().or_else(|| {
                let spec = self.client_model(&credential.id, canonical_model(requested))?;
                (spec.kind == "openai" && strip_prefix(&spec.id, credential) == key.1).then_some(spec)
            });
        }
        let wire = canonical_model(wire);
        let requested = self.client_model(&credential.id, canonical_model(requested));
        if requested
            .as_ref()
            .is_some_and(|spec| spec.user_defined && canonical_model(&spec.metadata_model_id) == wire)
        {
            return requested;
        }
        self.client_model(&credential.id, wire).or(requested)
    }

    /// A judge may only send the wire of the public registration selected for this credential.
    pub fn registered_judge_wire(&self, credential: &Credential, requested: &str, wire: &str) -> Option<Arc<Spec>> {
        let wire_base = canonical_model(wire);
        let spec = if openai_compat(credential) {
            self.execution_model(credential, requested, wire)?
        } else {
            let unprefixed = strip_prefix(requested, credential);
            let models = if is_api_key(credential) {
                config_models(credential)
            } else {
                Vec::new()
            };
            if let Some(selected) = configured_wires(credential, unprefixed, &models).into_iter().next() {
                if canonical_model(&selected.wire) != wire_base {
                    return None;
                }
                let id = selected.model.public_id();
                let registered = &self.clients.get(&credential.id)?.models;
                if unprefixed == requested {
                    registered.get(id)
                } else {
                    registered.get(&format!("{}/{id}", credential_prefix(credential)))
                }
                .cloned()?
            } else {
                self.client_model(&credential.id, canonical_model(requested))?
            }
        };
        let registered = if spec.metadata_model_id.is_empty() {
            &spec.id
        } else {
            &spec.metadata_model_id
        };
        (canonical_model(registered) == wire_base).then_some(spec)
    }

    /// Go `GetModelProviders`: most registrations first, then by name.
    pub fn model_providers(&self, model: &str) -> Vec<String> {
        let Some(&i) = self.index.get(model) else {
            return Vec::new();
        };
        let mut providers = self.models[i].providers.clone();
        providers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        providers.into_iter().map(|(p, _)| p).collect()
    }

    /// Go `util.GetProviderName`: exact ID, then the lowercased ID.
    pub fn providers(&self, model: &str) -> Vec<String> {
        if model.is_empty() {
            return Vec::new();
        }
        let exact = self.model_providers(model);
        if exact.is_empty() && model.go_lower() != model {
            return self.model_providers(&model.go_lower());
        }
        exact
    }

    /// Go `ClientSupportsModel`: case-insensitive membership.
    pub fn client_supports(&self, client: &str, model: &str) -> bool {
        let model = model.trim();
        !model.is_empty()
            && self
                .clients
                .get(client)
                .is_some_and(|c| c.models.keys().any(|id| id.go_eq_fold(model)))
    }

    /// Whether `client` registered anything (unregistered credentials never route).
    pub fn has_client(&self, client: &str) -> bool {
        self.clients.contains_key(client)
    }

    /// The models that `client` registered, prefixed names included.
    pub fn client_models(&self, client: &str) -> impl Iterator<Item = &str> {
        self.clients
            .get(client)
            .into_iter()
            .flat_map(|c| c.models.keys().map(String::as_str))
    }

    /// The model registered by one credential under `model`.
    pub fn client_model(&self, client: &str, model: &str) -> Option<Arc<Spec>> {
        let c = self.clients.get(client)?;
        c.models
            .get(model)
            .or_else(|| c.models.iter().find(|(id, _)| id.go_eq_fold(model)).map(|(_, m)| m))
            .cloned()
    }

    pub fn client_provider(&self, client: &str) -> Option<&str> {
        self.clients.get(client).map(|c| c.provider.as_str())
    }

    /// Go `GetModelInfo(id, provider)`.
    pub fn info(&self, id: &str, provider: Option<&str>) -> Option<Arc<Spec>> {
        let reg = &self.models[*self.index.get(id)?];
        provider
            .and_then(|p| reg.by_provider.get(p))
            .or(Some(&reg.info))
            .cloned()
    }

    /// Go `GetResponsesWebSearchCapability`: native web search across every route that
    /// registered exactly `model`. A route known not to support it wins; any unknown
    /// route makes the answer unknown.
    pub fn responses_web_search(&self, model: &str) -> Option<bool> {
        let model = model.trim();
        let routes: Vec<(&str, Option<bool>)> = self
            .clients
            .values()
            .filter_map(|c| c.models.get(model).map(|m| (c.provider.as_str(), m.native_web_search)))
            .collect();
        if routes.is_empty() {
            return None;
        }
        let mut unknown = false;
        for (provider, native) in routes {
            if native == Some(false) {
                return Some(false);
            }
            match provider_web_search_path(provider) {
                None => unknown = true,
                Some(false) => return Some(false),
                Some(true) => unknown |= native.is_none(),
            }
        }
        (!unknown).then_some(true)
    }

    /// Registered models in first-registration order, ignoring cooldown state.
    pub fn available(&self) -> impl Iterator<Item = &Spec> {
        self.models.iter().map(|r| r.info.as_ref())
    }

    /// Registered models a client may list or `auto` may pick (Go
    /// `modelRegistrationAvailability`), given each credential's state per model.
    // ponytail: Go recomputes projections only when a result or refresh is recorded, so
    // a model can stay hidden after its cooldown lapses; this reads live state instead.
    pub fn available_with<'a>(
        &'a self,
        state: impl Fn(&str, &str) -> Suspension + 'a,
    ) -> impl Iterator<Item = &'a Spec> {
        self.models.iter().filter_map(move |r| {
            let states = r.clients.iter().map(|client| state(client, &r.id));
            listable(states).then_some(r.info.as_ref())
        })
    }

    /// A method belongs in the catalog if the registrations that serve it are listable.
    pub fn lists_generation_method(
        &self,
        model: &str,
        method: &str,
        state: &impl Fn(&str, &str) -> Suspension,
    ) -> bool {
        let Some(&index) = self.index.get(model) else {
            return false;
        };
        listable(self.models[index].clients.iter().filter_map(|id| {
            let spec = self.clients.get(id)?.models.get(model)?;
            spec.supported_generation_methods
                .iter()
                .any(|m| m == method)
                .then(|| state(id, model))
        }))
    }

    /// Go `GetAvailableModelsByProvider`: the models `provider`'s credentials
    /// registered that are still listable counting only that provider's credentials,
    /// each with the first such credential's model info. Registration order (Go's is
    /// map order).
    pub fn available_by_provider(&self, provider: &str, state: impl Fn(&str, &str) -> Suspension) -> Vec<Arc<Spec>> {
        let provider = provider.trim().go_lower();
        if provider.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for r in &self.models {
            let mut clients = r
                .clients
                .iter()
                .filter_map(|id| Some((id, self.clients.get(id).filter(|c| c.provider == provider)?)))
                .peekable();
            let Some(info) = clients.peek().and_then(|(_, c)| c.models.get(&r.id)).cloned() else {
                continue;
            };
            if listable(clients.map(|(id, _)| state(id, &r.id))) {
                out.push(info);
            }
        }
        out
    }

    pub fn ids(&self) -> impl Iterator<Item = &str> {
        self.models.iter().map(|r| r.id.as_str())
    }
}
