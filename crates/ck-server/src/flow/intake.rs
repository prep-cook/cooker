//! Admission and reading the input: client key, early admission, then the body as its protocol reads it.

use ck_provider::executors::JobBinding;

use super::*;

mod body;

use body::read_input;

pub(crate) async fn handle(
    protocol: Protocol,
    path_value: Option<String>,
    rt: Arc<Runtime>,
    caller: Caller,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    handle_input(protocol, path_value, rt, caller, headers, Input::Http { limit, req }).await
}

pub(super) enum Input {
    Http { limit: Limit, req: axum::extract::Request },
    Socket { body: Bytes, turn: SocketTurn },
}

pub(super) struct SocketTurn {
    pub(super) pin: Arc<ck_data_control::continuation::SocketKey>,
    pub(super) execution: Arc<websocket::ExecutionSession>,
    pub(super) cancel: CancellationToken,
    pub(super) path: &'static str,
    pub(super) peer: Option<std::net::SocketAddr>,
}

pub(super) async fn handle_input(
    protocol: Protocol,
    path_value: Option<String>,
    rt: Arc<Runtime>,
    caller: Caller,
    headers: HeaderMap,
    mut input: Input,
) -> Response {
    let began = Instant::now();
    let snapshot = match &mut input {
        Input::Http { req, .. } => req
            .extensions_mut()
            .remove::<RoutingSnapshot>()
            .expect("inference routes capture a snapshot in client-key middleware"),
        Input::Socket { .. } => rt.routing_snapshot(),
    };
    // Step 1: the client key `require_client_key` matched, in the old candidate order
    // (`crate::net::access`). Its value selects the record; with open access every caller is
    // `Open`. A socket's turn is checked like a new request.
    let peer = match &input {
        Input::Http { .. } => None,
        Input::Socket { turn, .. } => turn.peer,
    };
    let record = match crate::net::access::record(&snapshot.view, peer, caller.principal.as_bytes()) {
        Ok(record) => record,
        Err(message) => {
            return match &input {
                Input::Http { req, .. } => crate::http::errors::local(req, 401, message),
                Input::Socket { .. } => respond::error_detail(401, message, "authentication_error"),
            };
        }
    };
    if matches!(protocol, Protocol::Image { .. } | Protocol::ImagePoll)
        && crate::inference::images::disabled(snapshot.view.config())
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (job, binding) = match requested_job(protocol, path_value.as_deref(), &rt, &caller, &input) {
        Ok(requested) => requested,
        Err(response) => return *response,
    };
    // Steps 2-3: the request ID and early admission, before any body byte is read.
    let request = match admit(&rt, record, protocol, job.is_some()) {
        Ok(request) => request,
        Err(refused) => return refused_admission(refused, record, protocol),
    };
    let mut call = admitted_call(protocol, &input, record, caller, headers, began);
    let local = |call: &Call, status: u16, response: Response| {
        log::local(call.origin.request_id(), call.reference.as_deref(), status, began);
        response
    };
    // Pin the registry (including provider catalog generations) before a slow upload.
    // Quota and ID refusals above need neither a registry nor a body.
    let registry = rt.registry_for(snapshot.view.config(), snapshot.epoch, &snapshot.credentials);
    match (binding, job) {
        (Some(binding), _) => call.pin_job(binding),
        (None, Some(id)) => {
            let failure = protocol.unbound_job(&rt, &registry, &snapshot, id);
            return local(&call, failure.status(), protocol.failure(&failure));
        }
        (None, None) => call.model = path_value.clone().unwrap_or_default(),
    }
    let native_route = native_post(protocol, &input, call.reference.as_deref()).is_some();
    let video_echo = match read_allowed(&rt, &request, &mut call, input, job, &snapshot, &registry).await {
        Ok(echo) => echo,
        Err(response) => return local(&call, response.status().as_u16(), *response),
    };
    call.observe(native_route);
    // A deferred poll's ID is in its body.
    let media_job = job.filter(|_| protocol != Protocol::DeferredPoll);
    serve(
        &rt,
        request,
        Arc::new(call),
        snapshot,
        registry,
        (media_job, video_echo.as_deref()),
    )
    .await
}

/// Early admission. A poll and a token count take no place of the key.
fn admit(rt: &Runtime, record: KeyRecord<'_>, protocol: Protocol, poll: bool) -> Result<RequestContext, Refused> {
    if poll || protocol.operation() == Operation::CountTokens {
        rt.control.admit_uncounted(record)
    } else {
        rt.control.admit(record)
    }
}

/// Reads the body into `call` and refuses a model the key may not use. Returns the fields a
/// video response echoes.
async fn read_allowed(
    rt: &Runtime,
    request: &RequestContext,
    call: &mut Call,
    input: Input,
    job: Option<&str>,
    snapshot: &RoutingSnapshot,
    registry: &Registry,
) -> Result<Option<Vec<u8>>, Box<Response>> {
    let read = read_input(rt, call, input, job, snapshot, registry).await?;
    let models = snapshot.view.models(call.access.principal.as_bytes());
    // A poll follows a job whose model was checked when it began.
    if job.is_none()
        && let Some(refusal) = policy::refused_model(call, read.asked.as_deref(), models)
    {
        request.withdraw();
        return Err(Box::new(refusal));
    }
    Ok(read.echo)
}

/// The job a poll names, and the credential and model it is bound to for this client.
type RequestedJob<'p> = (Option<&'p str>, Option<JobBinding>);

fn requested_job<'p>(
    protocol: Protocol,
    path: Option<&'p str>,
    rt: &Runtime,
    caller: &Caller,
    input: &Input,
) -> Result<RequestedJob<'p>, Box<Response>> {
    // A lookup never authorizes sending to a replacement credential.
    if let Some(id) = protocol.video_job(path, input)? {
        return Ok((Some(id), rt.executors.video_binding(caller, id)));
    }
    if let Some(id) = path.filter(|_| protocol == Protocol::ImagePoll) {
        return Ok((Some(id), rt.executors.image_binding(caller, id)));
    }
    if protocol != Protocol::DeferredPoll {
        return Ok((None, None));
    }
    let id = path.unwrap_or_default().trim();
    match rt.executors.chat_binding(caller, id) {
        Some(binding) => Ok((Some(id), Some(binding))),
        None => Err(Box::new(respond::error_detail(
            404,
            "Deferred completion not found or expired.",
            "invalid_request_error",
        ))),
    }
}

fn refused_admission(refused: Refused, record: KeyRecord<'_>, protocol: Protocol) -> Response {
    let reference = record.id();
    let clock = crate::observability::api::current_clock();
    let id = clock.request_id();
    match refused {
        Refused::Busy(_) => {
            log::refused(id, reference, 503, "server_busy");
            errors::busy()
        }
        Refused::Quota { reason, .. } => {
            let response = errors::quota(reason);
            log::refused(id, reference, response.status().as_u16(), refusal_name(reason));
            response
        }
        Refused::Full(full) => {
            log::refused(id, reference, 429, "too_many_requests");
            policy::full(protocol, full)
        }
    }
}

/// The request if it is a `POST` to `path` under a client key.
fn keyed_post<'i>(input: &'i Input, reference: Option<&str>, path: &str) -> Option<&'i axum::extract::Request> {
    match input {
        Input::Http { req, .. } if reference.is_some() && req.method() == Method::POST && req.uri().path() == path => {
            Some(req)
        }
        _ => None,
    }
}

/// The request if its response may be observed as a native stream.
fn native_post<'i>(
    protocol: Protocol,
    input: &'i Input,
    reference: Option<&str>,
) -> Option<&'i axum::extract::Request> {
    keyed_post(input, reference, "/v1/responses").filter(|_| matches!(protocol, Protocol::Responses { codex: false }))
}

/// What is known of the call before its body is read.
fn admitted_call(
    protocol: Protocol,
    input: &Input,
    record: KeyRecord<'_>,
    caller: Caller,
    headers: HeaderMap,
    began: Instant,
) -> Call {
    let reference = record.id().map(str::to_owned);
    let (method, alt, gemini_generate_without_alt) = match input {
        Input::Http { req, .. } => (
            req.method().clone(),
            protocol.alt(req.uri()),
            protocol.gemini_generate_without_alt(req.uri()),
        ),
        Input::Socket { .. } => (Method::GET, None, false),
    };
    Call {
        count_snapshot: keyed_post(input, reference.as_deref(), "/v1/messages/count_tokens")
            .filter(|_| protocol == Protocol::AnthropicCount)
            .and_then(|req| req.extensions().get().copied()),
        native_snapshot: native_post(protocol, input, reference.as_deref())
            .and_then(|req| req.extensions().get().copied()),
        uncatalogued: Default::default(),
        observation: None,
        gateway_dispatch: None,
        scope: responses_state::scope(record, &caller),
        socket: None,
        job_pin: None,
        protocol,
        method,
        alt,
        gemini_generate_without_alt,
        reference,
        session: Default::default(),
        // The session and conversation-prefix scope: the client key's id, nobody for open access.
        caller: record.id().unwrap_or_default().to_owned(),
        stream: false,
        model: String::new(),
        began,
        origin: crate::observability::api::current_clock(),
        access: caller,
        headers,
        body: Bytes::new(),
    }
}

impl Call {
    /// Sends a poll to the credential and the model its job was created with.
    fn pin_job(&mut self, binding: JobBinding) {
        self.model = if matches!(self.protocol, Protocol::Video(_)) && binding.model.trim().is_empty() {
            videos::XAI_MODEL.to_owned()
        } else {
            binding.model
        };
        self.job_pin = Some(binding.credential);
    }

    /// Joins the request's observation, and names the dispatches an observation may follow.
    fn observe(&mut self, native_route: bool) {
        self.observation = crate::observability::api::CHAT_OBSERVATION
            .try_with(Clone::clone)
            .ok()
            .flatten();
        self.gateway_dispatch = ((self.protocol == Protocol::Chat || native_route && self.stream)
            && !self.access.principal.is_empty()
            && self.socket.is_none())
        .then(crate::observability::api::current_request_id)
        .flatten()
        .map(|correlation| GatewayDispatch {
            correlation,
            ordinal: Default::default(),
        });
    }
}

fn refusal_name(reason: ck_quota::Refusal) -> &'static str {
    match reason {
        ck_quota::Refusal::Exhausted => "insufficient_quota",
        ck_quota::Refusal::StorageUnavailable => "quota_storage_unavailable",
    }
}
