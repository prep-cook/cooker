//! From the read input to the attempts: client fence, session, route and candidates, then the answer.

use http_body_util::BodyExt as _;

use super::*;
use crate::inference::dispatch::MediaKind;
use crate::inference::model_router::{Router, Settings};

/// Steps 5 on: the client fence, the session, the route and the candidates, then the
/// attempts.
pub(super) async fn serve(
    rt: &Arc<Runtime>,
    request: RequestContext,
    call: Arc<Call>,
    snapshot: RoutingSnapshot,
    registry: Arc<Registry>,
    media: (Option<&str>, client::MediaInput),
) -> Response {
    let id = call.origin.request_id();
    let local = |(status, response): Local| {
        log::local(id, call.reference.as_deref(), status, call.began);
        response
    };
    let request_id = local_id();
    let identity = Identity {
        request_id,
        stream_id: local_id(),
        attempt: 0,
        direction: Direction::Request,
    };
    let (mut upload, mut owned) = match client_fence(rt, &call, identity, media) {
        Ok(fenced) => fenced,
        Err(failure) => return local((failure.status(), call.protocol.failure(&failure))),
    };
    if let Some(obs) = &call.observation {
        obs.request_shape(&owned.document, &call.headers, call.stream);
    }
    let config = snapshot.view.config();
    let turn = if call.protocol.format() == Format::OpenAIResponse {
        match responses_state::begin(
            rt,
            &call.scope,
            call.socket.as_ref().map(|socket| &*socket.pin),
            &mut upload,
            &mut owned,
            identity,
            config,
        ) {
            Ok(turn) => turn,
            Err(refusal) => {
                upload.finish(Terminal::Gone);
                let response = refusal.response();
                return local((response.status().as_u16(), response));
            }
        }
    } else {
        None
    };
    let prepared = Prepared {
        upload: Arc::new(Upload(upload)),
        owned,
        request_id,
        turn,
        cancel: call.turn_cancel(turn),
    };
    if let Some(turn) = turn.filter(|turn| call.background(*turn) && !call.stream) {
        let cancel = rt.response_shutdown.child_token();
        let queued = match responses_state::background(rt, call.scope.clone(), turn, &call.model, cancel.clone()) {
            Ok(queued) => queued,
            Err(refusal) => {
                let response = refusal.response();
                return local((response.status().as_u16(), response));
            }
        };
        let rt = rt.clone();
        rt.tasks.clone().spawn(async move {
            let prepared = Prepared {
                cancel: Some(cancel),
                ..prepared
            };
            let answer = run(&rt, request, call, snapshot, registry, prepared).await;
            drop(answer);
            rt.responses.release(turn.id);
        });
        return queued;
    }
    foreground(rt, request, call, snapshot, registry, prepared).await
}

/// Step 5: the client fence. The request stream and the document read into it.
fn client_fence(
    rt: &Runtime,
    call: &Call,
    identity: Identity,
    media: (Option<&str>, client::MediaInput),
) -> Result<(Writer, OwnedRequest), Failure> {
    let store = &*rt.streams;
    let mut upload = store.create().map_err(|error| Failure::Exec(stored(&error)))?;
    let limit = call.body.len().max(crate::MAX_REQUEST_BYTES) as u64;
    match call.protocol.ingress(&mut upload, store, identity, limit, call, media) {
        Ok(owned) => Ok((upload, owned)),
        Err(error) => {
            upload.finish(Terminal::Gone);
            Err(if matches!(call.protocol, Protocol::Speech { .. }) {
                // Speech normalization already produced a valid document.
                Failure::Exec(codec_stop(error))
            } else {
                refused(error)
            })
        }
    }
}

struct Prepared {
    upload: Arc<Upload>,
    owned: OwnedRequest,
    request_id: LocalId,
    turn: Option<Turn>,
    cancel: Option<CancellationToken>,
}

/// A request answered on its own connection: it ends with its client, unless it runs without one.
/// A socket ends its turns itself.
async fn foreground(
    rt: &Arc<Runtime>,
    request: RequestContext,
    call: Arc<Call>,
    snapshot: RoutingSnapshot,
    registry: Arc<Registry>,
    mut prepared: Prepared,
) -> Response {
    if call.socket.is_some() || call.outlives_client(prepared.turn) {
        return run(rt, request, call, snapshot, registry, prepared).await;
    }
    let client = CancellationToken::new();
    prepared.cancel = Some(client.clone());
    // The client leaves by dropping this future, or the body of its response.
    let client = client.drop_guard();
    let response = run(rt, request, call, snapshot, registry, prepared).await;
    // Dropped with the body. Once the body has ended the attempt is settled, and it changes nothing.
    response.map(|body| {
        Body::new(body.map_err(move |error| {
            let _ = &client;
            error
        }))
    })
}

async fn run(
    rt: &Arc<Runtime>,
    mut request: RequestContext,
    call: Arc<Call>,
    snapshot: RoutingSnapshot,
    registry: Arc<Registry>,
    prepared: Prepared,
) -> Response {
    let config = snapshot.view.config().clone();
    // Locals, so that every exit drops the document before its request stream.
    let (upload, owned) = (prepared.upload, prepared.owned);
    let id = call.origin.request_id();
    let refuse = |failure: Failure| {
        let response = call.protocol.failure(&failure);
        log::local(id, call.reference.as_deref(), failure.status(), call.began);
        response
    };
    let include_usage = match asks_for_usage(&call, &owned) {
        Ok(include_usage) => include_usage,
        Err(error) => return refuse(refused(error)),
    };
    request.input = Some(input_ref(&upload));
    // The OAuth alias table of this request's configuration.
    let aliases = registry::global_aliases(&config);
    let session = resolve_session(&call);
    // Old `route`: an image-only or speech-only model serves only its own routes.
    if let Err(failure) = check_route_only(
        gojson::trim(canonical_model_raw(&call.model)),
        media_kind(call.protocol),
    ) {
        return refuse(failure);
    }
    let router_settings = router::eligible(&call).then(|| crate::inference::model_router::settings(&config));
    let model_router = router_settings
        .as_ref()
        .and_then(|settings| settings.router(&call.model));
    let (route, targets) = route(&call, &registry, &snapshot.credentials, &config);
    if unknown(&route) && model_router.is_none() {
        return refuse(Failure::UnknownModel(call.model.clone()));
    }
    let routed = Arc::new(routed(&call, config.routing(), route, &session));
    let run = Run {
        rt,
        request: &request,
        admitted: &request,
        routing: routed.routing.clone(),
        private: false,
        router_tokens: None,
        upload: &upload,
        call: &call,
        // The candidates over this credential set; each pick refreshes them from the store.
        candidates: build_candidates(
            &registry,
            &aliases,
            &snapshot.credentials,
            &routed.route,
            targets.as_deref(),
            &snapshot.rules,
            call.job_pin.as_deref(),
        ),
        config: config.clone(),
        rules: snapshot.rules.clone(),
        registry: registry.clone(),
        targets,
        credentials: call.observation.as_ref().map(|_| snapshot.credentials.clone()),
        epoch: snapshot.epoch,
        derived_session: session.derived.clone(),
        aliases: &aliases,
        request_id: prepared.request_id,
        include_usage,
        owned: Some(owned),
        turn: prepared.turn,
        cancel: prepared.cancel,
        number: 0,
        selected: None,
        trace: None,
    };
    let router = router_settings.as_deref().zip(model_router);
    run.answer(&routed, router, &snapshot, session.explicit).await
}

/// Whether the client asked for a usage chunk, which only Chat has an option for.
fn asks_for_usage(call: &Call, owned: &OwnedRequest) -> codec::Result<bool> {
    if call.protocol != Protocol::Chat {
        return Ok(false);
    }
    include_usage(owned.view().document)
}

/// The client's document in the request stream.
fn input_ref(upload: &Upload) -> DataRef {
    DataRef {
        kind: DataKind::Document,
        purpose: Purpose::Input,
        source: upload.0.id(),
        after: 0,
        generation: upload.0.id(),
    }
}

/// The session (old `scheduling::session::resolve`), unrelated to the request ID. The usage
/// records of `call` name it.
fn resolve_session(call: &Call) -> session::Session {
    let format = call.protocol.format();
    let resolved = session::resolve(format, &call.headers, &call.body, None, &call.caller);
    let execution = call.socket.as_ref().map(|socket| socket.execution.id.as_str());
    let _ = call
        .session
        .set(crate::observability::usage_record::SessionFacts::request(
            &resolved,
            execution,
            format,
            &call.headers,
            &call.body,
            &call.caller,
        ));
    resolved
}

fn media_kind(protocol: Protocol) -> Option<MediaKind> {
    match protocol {
        Protocol::Image { .. } | Protocol::ImagePoll => Some(MediaKind::Images),
        Protocol::Video(_) => Some(MediaKind::Videos),
        Protocol::Speech { .. } => Some(MediaKind::Speech),
        _ => None,
    }
}

/// The route (old `route`): the registry's providers for the name without its
/// thinking suffix, else for the name as sent; or a `load-balancers` entry's targets.
fn route(
    call: &Call,
    registry: &Registry,
    credentials: &[Arc<ck_provider::credential::Credential>],
    config: &Config,
) -> (RouteMatch, Option<Vec<ck_config::routing::Target>>) {
    let (mut route, targets) = if prompt::owns_model(call) {
        (prompt::route(), None)
    } else if matches!(call.protocol, Protocol::Search { .. }) {
        (codex_alpha::route(&call.model), None)
    } else if call.protocol.is_deferred() || call.job_pin.is_some() {
        // Deferred Chat and a pinned media job select xAI, not a public alias.
        (
            RouteMatch {
                model: gojson::trim(&call.model).to_owned(),
                providers: vec![ck_provider::xai::PROVIDER.to_owned()],
                ..RouteMatch::default()
            },
            None,
        )
    } else {
        candidate::route_match(registry, credentials, &call.model, config.load_balancers())
    };
    if unknown(&route) && canonical_model(&call.model) != call.model {
        route.providers = registry.providers(&call.model);
    }
    (route, targets)
}

/// Whether nothing serves the route's model.
fn unknown(route: &RouteMatch) -> bool {
    route.providers.is_empty() && route.load_balancer.is_none()
}

/// The request as selection sees it.
fn routed(
    call: &Call,
    routing: &ck_config::routing::Routing,
    route: RouteMatch,
    resolved: &session::Session,
) -> Routed {
    // Old `pickLCP`: with session affinity (always on a `load-balancers` route), a
    // request without an explicit session binds by its conversation prefix.
    let lcp = ((routing.session_affinity || route.load_balancer.is_some()) && !resolved.explicit)
        .then(|| session::lcp::lcp_request(call.protocol.format().as_str(), &call.body, &call.caller))
        .flatten();
    Routed {
        routing: Arc::new(routing.clone()),
        route,
        session: SessionKeys {
            caller: session::caller_scope(&call.caller),
            subagent: session::is_subagent_session(
                resolved.id.as_deref().unwrap_or_default(),
                resolved.parent.as_deref().unwrap_or_default(),
            ),
            session: resolved.id.clone(),
            parent: resolved.parent.clone(),
            fork: resolved.fork,
        },
        lcp,
    }
}

impl Run<'_> {
    /// Runs the attempts, a model router's first, and renders the client's response.
    async fn answer(
        mut self,
        routed: &Arc<Routed>,
        router: Option<(&Settings, (&Router, Option<&str>))>,
        snapshot: &RoutingSnapshot,
        explicit: bool,
    ) -> Response {
        let (id, call) = (self.call.origin.request_id(), self.call);
        let routed_response = match router {
            // A routed request goes over HTTP, and the judge's answer would be billed.
            Some(_) if self.warms_up() => Some(self.warm_up()),
            Some((settings, (router, suffix))) => {
                let benchmarks = snapshot.benchmarks.as_deref();
                self.routed_attempts(routed, router, settings, suffix, &snapshot.credentials, benchmarks)
                    .await
            }
            None => None,
        };
        let is_router = routed_response.is_some();
        let mut response = match routed_response {
            Some(response) => response,
            None if unknown(&routed.route) => {
                let failure = Failure::UnknownModel(self.call.model.clone());
                let response = call.protocol.failure(&failure);
                log::local(id, call.reference.as_deref(), failure.status(), call.began);
                return response;
            }
            None => {
                let outcome = self.attempts(routed, explicit).await;
                self.render(outcome)
            }
        };
        // Old `traced`: the entry that served, when `routing.providers` or a load balancer is in
        // play, so a config without them answers exactly as before.
        let providers = &routed.routing.providers;
        let routed_header =
            !providers.exclude.is_empty() || !providers.order.is_empty() || routed.route.load_balancer.is_some();
        if (routed_header || is_router)
            && let Some(value) = self
                .selected
                .as_deref()
                .and_then(|e| HeaderValue::from_bytes(e.as_bytes()).ok())
        {
            response.headers_mut().insert("x-ck-routed-provider", value);
        }
        if let Some(value) = self.trace {
            response.headers_mut().insert("x-ck-trace-id", value);
        }
        if self.number == 0 {
            log::local(id, call.reference.as_deref(), response.status().as_u16(), call.began);
        }
        response
    }
}

/// Chat `stream_options.include_usage`; absent or `null` options are `false`.
pub(super) fn include_usage(doc: &Document) -> codec::Result<bool> {
    let Some(options) = doc.member(doc.root(), "stream_options")? else {
        return Ok(false);
    };
    if !matches!(doc.node(options)?.value, Node::Object) {
        return Ok(false);
    }
    Ok(match doc.member(options, "include_usage")? {
        Some(flag) => matches!(doc.node(flag)?.value, Node::Bool(true)),
        None => false,
    })
}
