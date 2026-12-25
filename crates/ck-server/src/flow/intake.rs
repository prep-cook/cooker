//! Admission and reading the input: control key, early admission, then the body as its protocol reads it.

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
    // Step 1: the control key `require_client_key` matched, in the old candidate order
    // (`crate::net::access`). Its value selects the record; with open access every caller is
    // `Open`. The matched value scopes a legacy key's session identity (old
    // `caller.principal`).
    let Some(record) = snapshot.view.resolve(caller.principal.as_bytes()) else {
        return match &input {
            Input::Http { req, .. } => crate::http::errors::local(req, 401, "Invalid API key"),
            Input::Socket { .. } => respond::error_detail(401, "Invalid API key", "authentication_error"),
        };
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
    let request = match rt.control.admit(record) {
        Ok(request) => request,
        Err(refused) => return refused_admission(refused, record),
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
    let video_echo = match read_input(&rt, &mut call, input, job, &snapshot, &registry).await {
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

fn refused_admission(refused: Refused, record: KeyRecord<'_>) -> Response {
    let reference = match record {
        KeyRecord::Control(reference) => Some(reference),
        KeyRecord::Open | KeyRecord::Legacy => None,
    };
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
    }
}

/// The request if it is a `POST` to `path` under a control key.
fn control_post<'i>(input: &'i Input, reference: Option<&str>, path: &str) -> Option<&'i axum::extract::Request> {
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
    control_post(input, reference, "/v1/responses").filter(|_| matches!(protocol, Protocol::Responses { codex: false }))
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
    let reference = match record {
        KeyRecord::Control(reference) => Some(reference.to_owned()),
        KeyRecord::Open | KeyRecord::Legacy => None,
    };
    let (method, alt, gemini_generate_without_alt) = match input {
        Input::Http { req, .. } => (
            req.method().clone(),
            protocol.alt(req.uri()),
            protocol.gemini_generate_without_alt(req.uri()),
        ),
        Input::Socket { .. } => (Method::GET, None, false),
    };
    Call {
        count_snapshot: control_post(input, reference.as_deref(), "/v1/messages/count_tokens")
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
        // The session and conversation-prefix scope: a control key's `ref`,
        // a legacy key's value, nobody for open access.
        caller: match record {
            KeyRecord::Control(reference) => reference.to_owned(),
            KeyRecord::Legacy => caller.principal.clone(),
            KeyRecord::Open => String::new(),
        },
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
        ck_quota::Refusal::NotInitialized => "quota_not_initialized",
    }
}
