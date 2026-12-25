//! Model choice and private judgment at the existing route seam.

use super::*;
use crate::inference::model_router::{self, BenchmarkCatalog, Decision, Rated, Router, Settings};
use crate::observability::usage_record::SessionFacts;
use ck_data_control::select::balance;
use ck_provider::codec::{internal, media};
use ck_provider::exec::{ResolvedModel, ResolvedSource};
use ck_quota::upstream::Member;

fn rated_specs<'a>(
    model: &'a str,
    entry: Option<&'a model_router::Entry>,
    specs: &'a [Arc<registry::Spec>],
    benchmarks: &'a BenchmarkCatalog,
) -> impl Iterator<Item = Rated> + 'a {
    specs
        .iter()
        .flat_map(move |spec| model_router::measured(model, entry, spec, benchmarks))
}

mod system_one;

pub(super) const REPLY_LIMIT: usize = 1 << 20;
const JUDGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const INSTRUCTIONS: &str = "How hard is this coding-agent task for a capable model? Judge the depth of reasoning it needs, not the amount of typing.";
const CRITERIA: [&str; 5] = [
    "trivial: a fixed answer, a lookup, or a mechanical edit with everything specified",
    "routine: a small, well-specified change in familiar code",
    "moderate: multi-step work, or a bug with a reproducible cause; some design choices",
    "hard: debugging without a clear repro, or design where subtle mistakes are likely",
    "frontier: correctness proofs, concurrency or security analysis, research-level problems",
];

pub(super) fn eligible(call: &Call) -> bool {
    call.job_pin.is_none()
        && matches!(
            call.protocol.operation(),
            Operation::Generate | Operation::Compact | Operation::CountTokens
        )
}

impl Run<'_> {
    pub(super) fn owner_ended(&self) -> bool {
        self.rt.response_shutdown.is_cancelled() || self.cancel.as_ref().is_some_and(CancellationToken::is_cancelled)
    }

    pub(super) fn bind_route(&mut self, route: &RouteMatch, targets: Option<Vec<ck_config::routing::Target>>) {
        let (epoch, credentials) = self.rt.store.epoch_snapshot();
        self.candidates = build_candidates(
            &self.registry,
            self.aliases,
            &credentials,
            route,
            targets.as_deref(),
            &self.rules,
            self.call.job_pin.as_deref(),
        );
        self.epoch = epoch;
        self.targets = targets;
        self.selected = None;
    }

    /// The capability of a routed request's target. A direct request has one only for a
    /// configured model that declares its thinking, whose levels bound the request's.
    pub(super) fn target_capability(&self, candidate: &ProviderCandidate, alias: &str) -> Option<ResolvedModel> {
        let credential = &candidate.credential;
        let spec = self
            .registry
            .execution_model(credential, &candidate.route_model, alias)
            .filter(|spec| self.router_tokens.is_some() || spec.explicit_thinking)?;
        let source = if registry::is_api_key(credential) || ck_provider::openai_compat::handles(&credential.provider) {
            ResolvedSource::ApiKey
        } else if credential.provider == "codex" {
            ResolvedSource::CodexOAuth
        } else {
            ResolvedSource::Registered
        };
        let mut info = spec.to_info();
        info.id = canonical_model(alias).to_owned();
        info.raw.insert("id".into(), info.id.clone().into());
        Some(ResolvedModel { info, source })
    }

    pub(super) fn router_admits(&self, candidate: &ProviderCandidate, route: &RouteMatch) -> bool {
        let Some(tokens) = self.router_tokens else {
            return true;
        };
        let wire_route = attempt_model(candidate, route);
        let (aliases, _) = registry::execution_models(self.aliases, &candidate.credential, &wire_route);
        !balance::excludes(&self.routing.providers, candidate)
            && aliases.iter().any(|alias| self.alias_fits(candidate, alias, tokens))
    }

    pub(super) fn alias_admitted(&self, candidate: &ProviderCandidate, alias: &str) -> bool {
        match self.router_tokens {
            Some(tokens) => self.alias_fits(candidate, alias, tokens),
            // The private judge shares the native pair check: a pair System One must
            // decline is never retried as an ordinary Chat send of the invented name.
            None if self.private => self
                .registry
                .registered_judge_wire(&candidate.credential, &candidate.route_model, alias)
                .is_some(),
            None => true,
        }
    }

    fn alias_fits(&self, candidate: &ProviderCandidate, alias: &str, tokens: usize) -> bool {
        self.registry
            .execution_model(&candidate.credential, &candidate.route_model, alias)
            .is_some_and(|spec| fits(&spec, tokens))
    }

    fn measure(
        &self,
        settings: &Settings,
        router: &Router,
        credentials: &[Arc<ck_provider::credential::Credential>],
        tokens: usize,
        benchmarks: Option<&BenchmarkCatalog>,
    ) -> (Vec<String>, Vec<Rated>) {
        let mut available = Vec::new();
        let mut rated = Vec::new();
        let configured = router.entries.iter().map(|e| (e.model.as_str(), Some(e)));
        let implicit = self
            .registry
            .available_with(|_, _| registry::Suspension::None)
            .map(|spec| (spec.id.as_str(), None));
        let entries: Box<dyn Iterator<Item = _>> = if router.entries.is_empty() {
            Box::new(implicit)
        } else {
            Box::new(configured)
        };
        let control = self.rt.control.selector();
        let now = Instant::now();
        for (model, entry) in entries {
            if settings.router(model).is_some() {
                continue;
            }
            let (route, targets) =
                candidate::route_match(&self.registry, credentials, model, self.config.load_balancers());
            let members = build_candidates(
                &self.registry,
                self.aliases,
                credentials,
                &route,
                targets.as_deref(),
                &self.rules,
                None,
            );
            let fitting = members
                .iter()
                .filter_map(|member| {
                    let specs = self.ready_specs(member, &route, router, tokens, now);
                    (!specs.is_empty()).then_some((member, specs))
                })
                .collect::<Vec<_>>();
            let refs: Vec<&dyn Member> = fitting.iter().map(|(c, _)| c.as_ref() as &dyn Member).collect();
            let ready = control.upstream().ready(&refs, now);
            let eligible = |c: &ProviderCandidate, live: bool, tier: Option<&str>| {
                live && tier.is_none_or(|tier| entry_name(c).go_eq_fold(tier))
            };
            let tier = match &route.load_balancer {
                Some(tiers) => match tiers.iter().find(|tier| {
                    fitting
                        .iter()
                        .zip(&ready)
                        .any(|((c, _), live)| eligible(c, *live, Some(tier)))
                }) {
                    Some(tier) => Some(tier.as_str()),
                    None => continue,
                },
                None => None,
            };
            let mut eligible = fitting
                .iter()
                .zip(&ready)
                .filter(|((c, _), live)| eligible(c, **live, tier))
                .peekable();
            if eligible.peek().is_none() {
                continue;
            }
            available.push(model.to_owned());
            if let Some(benchmarks) = benchmarks {
                rated.extend(eligible.flat_map(|((_, specs), _)| rated_specs(model, entry, specs, benchmarks)));
            }
        }
        (available, rated)
    }

    fn ready_specs(
        &self,
        c: &ProviderCandidate,
        route: &RouteMatch,
        router: &Router,
        tokens: usize,
        now: Instant,
    ) -> Vec<Arc<registry::Spec>> {
        if c.disabled() || balance::excludes(&router.routing.providers, c) || !self.rt.store.can_dispatch(&c.credential)
        {
            return Vec::new();
        }
        let model = attempt_model(c, route);
        let (aliases, _) = registry::execution_models(self.aliases, &c.credential, &model);
        let pooled = aliases.len() > 1;
        aliases
            .iter()
            .filter_map(|alias| {
                let state = registry::state_model(&c.model, &model, alias, pooled);
                let spec = self.registry.execution_model(&c.credential, &c.route_model, alias)?;
                (fits(&spec, tokens) && !self.rt.control.selector().blocked(c, &state, now)).then_some(spec)
            })
            .collect()
    }

    pub(super) async fn routed_attempts(
        &mut self,
        public: &Arc<Routed>,
        model_router: &Router,
        settings: &Settings,
        suffix: Option<&str>,
        pinned: &[Arc<ck_provider::credential::Credential>],
        benchmarks: Option<&BenchmarkCatalog>,
    ) -> Option<Response> {
        let tokens = model_router::estimate_tokens(&self.call.body);
        let (available, rated) = self.measure(settings, model_router, pinned, tokens, benchmarks);
        if available.is_empty() {
            return None;
        }
        let counting = self.call.protocol.operation() == Operation::CountTokens;
        let key = public
            .session
            .session
            .clone()
            .map(|id| (model_router.name.clone(), session::caller_scope(&self.call.caller), id));
        let mut decision = self
            .decide(model_router, settings, suffix, &key, &available, &rated, tokens, pinned)
            .await?;
        if self.owner_ended() {
            return Some(self.call.protocol.failure(&Failure::Exec(ended(Terminal::Cancelled))));
        }
        self.routing = model_router.routing.clone();
        self.router_tokens = Some(tokens);
        loop {
            let (_, credentials) = self.rt.store.epoch_snapshot();
            let (route, targets) = candidate::route_match(
                &self.registry,
                &credentials,
                &decision.model,
                self.config.load_balancers(),
            );
            self.bind_route(&route, targets);
            let routed = Arc::new(Routed {
                route,
                routing: self.routing.clone(),
                ..(**public).clone()
            });
            let outcome = self.attempts(&routed, false).await;
            if matches!(outcome, AttemptOutcome::Exhausted(_)) && !self.owner_ended() {
                let (_, live) = self.rt.store.epoch_snapshot();
                let (available, rated) = self.measure(settings, model_router, &live, tokens, benchmarks);
                if decision.advance(&rated, &available, suffix) {
                    continue;
                }
            }
            if !counting
                && matches!(outcome, AttemptOutcome::Committed(_))
                && let (Some(key), Some(binding)) = (key, decision.rated)
            {
                self.rt.model_router.commit(key, binding, Instant::now());
            }
            let mut response = self.render(outcome);
            let model = canonical_model(&decision.model);
            if let Ok(value) = HeaderValue::from_bytes(model.as_bytes()) {
                response.headers_mut().insert("x-ck-routed-model", value);
            }
            return Some(response);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn decide(
        &self,
        model_router: &Router,
        settings: &Settings,
        suffix: Option<&str>,
        key: &Option<model_router::BindingKey>,
        available: &[String],
        rated: &[Rated],
        tokens: usize,
        pinned: &[Arc<ck_provider::credential::Credential>],
    ) -> Option<Decision> {
        let counting = self.call.protocol.operation() == Operation::CountTokens;
        let bound = key
            .as_ref()
            .and_then(|key| self.rt.model_router.bound(key, Instant::now(), !counting))
            .filter(|bound| {
                available.iter().any(|candidate| {
                    let (model, effort) = model_router::split(candidate);
                    model.go_eq_fold(&bound.model)
                        && effort.is_none_or(|effort| {
                            model_router::split(&bound.pattern)
                                .1
                                .is_some_and(|used| effort.trim().eq_ignore_ascii_case(used.trim()))
                        })
                })
            });
        let retain = bound.is_some() && (counting || rated.is_empty() || !model_router::fresh_turn(&self.call.body));
        let grade = if !counting && !retain && !rated.is_empty() && settings.router(&model_router.judge).is_none() {
            self.judge(&model_router.judge, pinned).await
        } else {
            None
        };
        // Without benchmarks a router that lists no models starts on the newest one.
        let first = if model_router.entries.is_empty() {
            self.registry
                .available_with(|_, _| registry::Suspension::None)
                .filter(|spec| available.contains(&spec.id))
                .reduce(|newest, spec| if spec.created > newest.created { spec } else { newest })
                .map(|spec| spec.id.as_str())
        } else {
            available.first().map(String::as_str)
        };
        let mut decision = Decision::choose(model_router, rated, first, &self.call.body, tokens, suffix, grade)?;
        if let Some(bound) = bound
            && (retain || decision.rated.as_ref().is_none_or(|pick| pick.index <= bound.index))
        {
            // A newly graded turn falls back within its own requirement, not the bound model's.
            let need = if retain { Some(bound.index) } else { decision.need };
            decision = Decision::choosing_bound(model_router, bound, need, suffix);
        }
        Some(decision)
    }

    async fn judge_chat(&self, model: &str, task: &str) -> Option<f64> {
        let call = self.judge_call(model, task)?;
        let request = self.rt.control.private_exchange().ok()?;
        let request_id = local_id();
        let store = &*self.rt.streams;
        let mut upload = store.create().ok()?;
        let identity = Identity {
            request_id,
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Request,
        };
        let owned = match Protocol::Chat.ingress(&mut upload, store, identity, 16384, &call, (None, None)) {
            Ok(owned) => owned,
            Err(_) => {
                upload.finish(Terminal::Gone);
                return None;
            }
        };
        let upload = Arc::new(Upload(upload));
        let cancel = self.rt.response_shutdown.child_token();
        // A client that leaves drops this future.
        let _client = cancel.clone().drop_guard();
        let (epoch, credentials) = self.rt.store.epoch_snapshot();
        let (route, targets) =
            candidate::route_match(&self.registry, &credentials, model, self.config.load_balancers());
        let routed = Arc::new(Routed {
            routing: Arc::new(self.config.routing().clone()),
            route,
            session: SessionKeys::default(),
            lcp: None,
        });
        let mut judge = Run {
            rt: self.rt,
            request: &request,
            admitted: self.admitted,
            upload: &upload,
            call: &call,
            config: self.config.clone(),
            routing: routed.routing.clone(),
            rules: self.rules.clone(),
            registry: self.registry.clone(),
            targets: None,
            candidates: Arc::new([]),
            credentials: None,
            epoch,
            derived_session: None,
            aliases: self.aliases,
            request_id,
            include_usage: false,
            owned: Some(owned),
            turn: None,
            cancel: Some(cancel.clone()),
            number: 0,
            selected: None,
            trace: None,
            private: true,
            router_tokens: None,
        };
        judge.bind_route(&routed.route, targets);
        let exchange = judge.attempts(&routed, false);
        tokio::pin!(exchange);
        let outcome = tokio::select! {
            biased;
            _ = cancelled(self.cancel.as_ref()) => None,
            _ = self.rt.response_shutdown.cancelled() => None,
            _ = tokio::time::sleep(JUDGE_TIMEOUT) => None,
            result = &mut exchange => Some(result),
        };
        if let Some(AttemptOutcome::Judged(grade)) = outcome {
            return grade.map(f64::from);
        }
        if outcome.is_none() {
            cancel.cancel();
            let _ = exchange.await;
        }
        None
    }
    fn judge_call(&self, model: &str, task: &str) -> Option<Arc<Call>> {
        let mut rubric = format!("{INSTRUCTIONS} Reply with one digit only:");
        use std::fmt::Write;
        for (i, criterion) in CRITERIA.iter().enumerate() {
            let _ = write!(rubric, "\n{i} {criterion}");
        }
        let body = serde_json::to_vec(&serde_json::json!({"model":model,"messages":[
            {"role":"system","content":rubric}, {"role":"user","content":task},
        ]}))
        .ok()?;
        if let Some(obs) = &self.call.observation {
            obs.discard();
        }
        // The judge's usage record names the session its own messages derive.
        let (format, headers, caller) = (Protocol::Chat.format(), HeaderMap::new(), &self.call.caller);
        let session = session::resolve(format, &headers, &body, None, caller);
        let session = SessionFacts::request(&session, None, format, &headers, &body, caller);
        Some(Arc::new(Call {
            count_snapshot: None,
            native_snapshot: None,
            observation: None,
            gateway_dispatch: None,
            uncatalogued: Default::default(),
            scope: self.call.scope.clone(),
            socket: None,
            job_pin: None,
            protocol: Protocol::Chat,
            method: Method::POST,
            alt: None,
            gemini_generate_without_alt: false,
            reference: self.call.reference.clone(),
            session: session.into(),
            caller: self.call.caller.clone(),
            stream: false,
            model: model.to_owned(),
            began: Instant::now(),
            origin: self.call.origin.clone(),
            access: self.call.access.clone(),
            headers,
            body: body.into(),
        }))
    }
}

pub(super) fn attempt_model<'a>(candidate: &'a ProviderCandidate, route: &RouteMatch) -> std::borrow::Cow<'a, str> {
    let (base, pinned) = model_router::split(&candidate.route_model);
    let (_, chosen) = model_router::split(&route.model);
    match (pinned, chosen) {
        (None, Some(chosen)) => std::borrow::Cow::Owned(model_router::with_suffix(base, Some(chosen))),
        _ => std::borrow::Cow::Borrowed(&candidate.route_model),
    }
}

fn fits(spec: &registry::Spec, tokens: usize) -> bool {
    let window = if spec.context_length > 0 {
        spec.context_length
    } else {
        spec.input_token_limit
    };
    window <= 0 || tokens as i64 <= window
}

/// Retains only the first digit, but accepts it only at canonical completion.
pub(super) async fn private_grade(handle: &mut Writer, reader: &mut Reader) -> codec::Result<Option<u32>> {
    let mut digit = None;
    let mut content_media = None;
    while let Some(Read::Record(lease)) = reader.next().await {
        let kind = lease.record().kind;
        if kind == Kind::Done as u32 {
            return Ok(digit.filter(|d| *d <= 4));
        }
        if digit.is_some() {
            continue;
        }
        match kind {
            kind if kind == Kind::Chunk as u32 => {
                let (_, doc) = internal::decode(handle, lease)?;
                digit = inline_grade_digit(&doc)?;
            }
            kind if kind == Kind::MediaStart as u32 => {
                let (_, doc) = internal::decode(handle, lease)?;
                content_media = grade_media(&doc)?.or(content_media);
            }
            kind if content_media.is_some() && (kind == Kind::Data as u32 || kind == Kind::MediaEnd as u32) => {
                let (_, doc) = internal::decode(handle, lease)?;
                let x = doc.required(doc.root(), "x_ck")?;
                if Some(media::media_id(&doc, x)?) != content_media {
                    continue;
                }
                if kind == Kind::MediaEnd as u32 {
                    content_media = None;
                    continue;
                }
                let Node::String(text) = doc.node(doc.required(doc.root(), "bytes")?)?.value else {
                    return Err(codec::Error::Schema);
                };
                media::decode_base64(&doc, text, |bytes| {
                    digit = digit.or_else(|| bytes.iter().find(|b| b.is_ascii_digit()).map(|b| u32::from(*b - b'0')));
                    Ok(())
                })?;
            }
            _ => {}
        }
    }
    Ok(None)
}

fn inline_grade_digit(doc: &Document) -> codec::Result<Option<u32>> {
    let Some(choices) = doc.member(doc.root(), "choices")? else {
        return Ok(None);
    };
    for choice in doc.children(choices)? {
        if doc.unsigned(doc.required(choice, "index")?)? != 0 {
            continue;
        }
        let Some(delta) = doc.member(choice, "delta")? else {
            continue;
        };
        let Some(content) = doc.member(delta, "content")? else {
            continue;
        };
        if matches!(doc.node(content)?.value, Node::Null) {
            continue;
        }
        let mut chars = doc.chars(content)?;
        while let Some(ch) = chars.next_scalar()? {
            if ch.is_ascii_digit() {
                return Ok(ch.to_digit(10));
            }
        }
    }
    Ok(None)
}

fn grade_media(doc: &Document) -> codec::Result<Option<LocalId>> {
    let root = doc.root();
    let x = doc.required(root, "x_ck")?;
    let Some(choice) = doc.member(x, "choice_index")? else {
        return Ok(None);
    };
    let Some(attributes) = doc.member(root, "attributes")? else {
        return Ok(None);
    };
    if doc.unsigned(choice)? == 0
        && doc.string_is(doc.required(root, "kind")?, "text")?
        && let Some(field) = doc.member(attributes, "field")?
        && doc.string_is(field, "content")?
    {
        return media::media_id(doc, x).map(Some);
    }
    Ok(None)
}
