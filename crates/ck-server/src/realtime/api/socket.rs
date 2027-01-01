//! The call sideband (sideband.go `HandleSideband`) and the standard Realtime WebSocket
//! both dial an upstream socket and run a live session ([`super::session`]) until
//! either side closes. The credential is chosen before the upstream session opens and stays
//! pinned to it; a sideband reuses the call's own.
//!
//! A sideband claims its call while it runs: a second join gets 409, the call does not
//! expire meanwhile, a hangup ends the session, and the call is forgotten when it ends.
//! With `realtime.max-sockets-per-key` set, a key's socket past it is refused before dialling.

use std::sync::Arc;

use axum::Extension;
use axum::extract::rejection::PathRejection;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::Response;
use ck_provider::codex_live::{self as live, DialError, LiveSocket, LiveTarget, Sideband};
use ck_translate::realtime::Events;
use tokio_util::sync::CancellationToken;
use wreq::ws::message as up;

use super::calls::{Claim, ClaimGuard};
use super::http::{HANDSHAKE_HEADERS, copy_headers, header_text};
use super::session::{self, Opened};
use super::{Live, LiveModel, Principal, header_session, live_error, realtime_error, select_oauth, trace, with_trace};
use crate::runtime::state::Runtime;

/// gorilla `tokenListContainsValue`: `token` is one of the comma-separated values.
fn has_token(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    headers.get_all(name).iter().any(|v| {
        String::from_utf8_lossy(v.as_bytes())
            .split(',')
            .any(|t| t.trim_matches([' ', '\t']).eq_ignore_ascii_case(token))
    })
}

/// gorilla `IsWebSocketUpgrade`: `Connection` lists `upgrade` and `Upgrade` lists
/// `websocket`.
fn is_upgrade(headers: &HeaderMap) -> bool {
    has_token(headers, header::CONNECTION, "upgrade") && has_token(headers, header::UPGRADE, "websocket")
}

/// The rest of gorilla's `Upgrader.Upgrade` checks, which run after the upstream dial:
/// version 13 among the offered versions and a challenge key of 16 base64 bytes.
fn acceptable_handshake(headers: &HeaderMap) -> bool {
    use base64::Engine;
    let key = header_text(headers, header::SEC_WEBSOCKET_KEY);
    has_token(headers, header::SEC_WEBSOCKET_VERSION, "13")
        && base64::engine::general_purpose::STANDARD
            .decode(key.as_bytes())
            .is_ok_and(|k| k.len() == 16)
}

/// Lets axum's upgrade extractor accept what gorilla accepts: it wants exactly
/// `Upgrade: websocket` and `Sec-WebSocket-Version: 13`, gorilla token lists. Neither
/// header is forwarded upstream.
pub(super) async fn normalize_upgrade(mut req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let headers = req.headers_mut();
    if is_upgrade(headers) && has_token(headers, header::SEC_WEBSOCKET_VERSION, "13") {
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        headers.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
    }
    next.run(req).await
}

/// gorilla `Subprotocols`: the first `Sec-WebSocket-Protocol` header, comma separated.
pub(super) fn subprotocols(headers: &HeaderMap) -> Vec<String> {
    let value = header_text(headers, header::SEC_WEBSOCKET_PROTOCOL);
    let value = value.trim();
    if value.is_empty() {
        return Vec::new();
    }
    value.split(',').map(|p| p.trim().to_owned()).collect()
}

fn upgrade_required(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    response
}

fn bad_handshake() -> Response {
    let mut response = live_error(
        400,
        "The WebSocket handshake is not valid: check Connection, Upgrade, Sec-WebSocket-Version (13) and Sec-WebSocket-Key.",
    );
    let h = response.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert(header::SEC_WEBSOCKET_VERSION, HeaderValue::from_static("13"));
    response
}

/// Everything a WebSocket route receives.
pub(super) struct Inbound {
    rt: Arc<Runtime>,
    live: Arc<Live>,
    principal: Principal,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
}

/// `GET /v1/live/{call_id}`.
pub(super) async fn live_sideband(
    State(rt): State<Arc<Runtime>>,
    Extension(live): Extension<Arc<Live>>,
    Extension(principal): Extension<Principal>,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let inbound = Inbound {
        rt,
        live,
        principal,
        headers,
        ws,
    };
    sideband(inbound, Sideband::Frameless, path_param(path)).await
}

/// `GET /v1/realtime/calls/{call_id}`.
pub(super) async fn calls_sideband(
    State(rt): State<Arc<Runtime>>,
    Extension(live): Extension<Arc<Live>>,
    Extension(principal): Extension<Principal>,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let inbound = Inbound {
        rt,
        live,
        principal,
        headers,
        ws,
    };
    sideband(inbound, Sideband::Calls, path_param(path)).await
}

/// `GET /v1/realtime` (`HandleRealtimeWebsocket`): a sideband when `call_id` is given,
/// else a standard Realtime session.
pub(super) async fn realtime(
    State(rt): State<Arc<Runtime>>,
    Extension(live): Extension<Arc<Live>>,
    Extension(principal): Extension<Principal>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let query = |name| {
        crate::net::access::query_get(uri.query().unwrap_or_default(), name)
            .map(|v| String::from_utf8_lossy(&v).trim().to_owned())
            .unwrap_or_default()
    };
    let inbound = Inbound {
        rt,
        live,
        principal,
        headers,
        ws,
    };
    let call_id = query("call_id");
    if !call_id.is_empty() {
        return sideband(inbound, Sideband::Query, call_id).await;
    }
    direct(inbound, query("model")).await
}

fn path_param(path: Result<Path<String>, PathRejection>) -> String {
    path.map(|Path(id)| id.trim().to_owned()).unwrap_or_default()
}

/// `HandleSideband`.
async fn sideband(inbound: Inbound, style: Sideband, call_id: String) -> Response {
    let Inbound {
        rt,
        live,
        principal,
        headers,
        ws,
    } = inbound;
    if !is_upgrade(&headers) {
        return upgrade_required(live_error(426, "WebSocket upgrade required"));
    }
    if !live::valid_call_id(&call_id) {
        return live_error(400, "Invalid Codex live call ID");
    }
    let guard = match live.calls.claim(&call_id) {
        Claim::Acquired(call) => ClaimGuard::new(live.calls.clone(), call),
        Claim::Busy => return live_error(409, "Codex live session already joining"),
        Claim::Missing => return live_error(404, "Codex live session not found"),
    };
    let call = guard.call.clone();
    let Some(meter) = call.meter.clone() else {
        return live_error(404, "Codex live session not found");
    };
    if let Some(rejection) = sideband_scope(&principal, &call) {
        return rejection;
    }
    let Some(slot) = live.sockets.take(&principal.key) else {
        return socket_limit(&live, Some(&call_id));
    };
    let selection_headers = principal.selection_headers(&headers);
    let mut reserved = match session::reserve(&rt, &principal.request, Events::Sideband, None) {
        Ok(reserved) => reserved,
        Err(response) => return *response,
    };
    // Go: a pick pinned to the call's credential that lasts as long as this relay.
    let pinned = Some(call.auth_id.as_str());
    let model = LiveModel::Codex(None);
    let lease = match select_oauth(&rt, &principal, pinned, &model, &selection_headers, &[], Some(&call_id)) {
        Ok(lease) => lease,
        Err(rejection) => return rejection.render(),
    };
    let credential = lease.credential().clone();
    let trace = trace(&credential);
    let target = LiveTarget {
        credential: &credential,
        cfg: principal.routing.view.config(),
        client: &selection_headers,
        session: header_session(&selection_headers, &[], Some(&call_id), &call.session_id),
        capture: Default::default(),
    };
    let url = live::sideband_url(&rt.executors.codex.live_endpoints().api_base, style, &call_id);
    let dial =
        rt.executors
            .codex
            .live_websocket(&target, &url, live::protocol_headers(&headers), subprotocols(&headers));
    let connect = async {
        let refusal = |status| live_error(status, "Codex live sideband upstream unavailable");
        dial.await.map_err(|error| Box::new(dial_failed(error, refusal)))
    };
    let upstream = match reserved.connect(&rt, &credential, connect).await {
        Ok(upstream) => upstream,
        Err(error) => return with_trace(*error, &trace),
    };
    let Some(ws) = ws.ok().filter(|_| acceptable_handshake(&headers)) else {
        return with_trace(bad_handshake(), &trace);
    };
    let opened = Opened {
        rt: rt.clone(),
        settings: live.settings,
        events: Events::Sideband,
        upstream_model: String::new(),
        credential: credential.clone(),
        call_id: Some(call_id.clone()),
        facts: sideband_facts(&principal, &headers, &call, &lease),
        meter,
        hangup: call.ended.clone(),
    };
    upgrade(ws, upstream, opened, reserved, move || end_sideband(guard, slot, lease))
}

fn sideband_scope(principal: &Principal, call: &super::calls::Call) -> Option<Response> {
    if let Some(secret) = &principal.secret {
        if call.secret_principal.is_empty() || secret.principal != call.secret_principal {
            return Some(realtime_error(
                403,
                "Realtime client secret is not valid for this call",
                "realtime_client_secret_scope_mismatch",
            ));
        }
    } else if !call.owner_key.is_empty()
        && (principal.key != call.owner_key || principal.provider != call.owner_provider)
    {
        return Some(realtime_error(
            403,
            "Realtime call belongs to another API principal",
            "realtime_call_scope_mismatch",
        ));
    }
    None
}

fn end_sideband(mut guard: ClaimGuard, slot: super::Slot, lease: crate::flow::Lease) {
    guard.consume = true;
    drop(slot);
    // Ending the call closes its media; the pick ends once that close finished.
    let media = guard.call.media.clone();
    drop(guard);
    match media {
        Some(media) => media.after_close(Box::new(move || drop(lease))),
        None => drop(lease),
    }
}

fn socket_facts(principal: &Principal, headers: &HeaderMap, model: &str, lease: &crate::flow::Lease) -> session::Facts {
    principal.facts(
        headers,
        axum::http::Method::GET,
        "/v1/realtime",
        model,
        lease.selection_description(),
    )
}

fn sideband_facts(
    principal: &Principal,
    headers: &HeaderMap,
    call: &super::calls::Call,
    lease: &crate::flow::Lease,
) -> session::Facts {
    let mut facts = socket_facts(principal, headers, "", lease);
    if principal.request.cost_limited() {
        // The call stays charged at the price of its own model.
        facts.models = Some(vec![call.model.clone()]);
    }
    facts
}

/// Refuses a socket past `realtime.max-sockets-per-key` and logs its end.
fn socket_limit(live: &Live, call_id: Option<&str>) -> Response {
    tracing::warn!(
        request_id = crate::observability::api::current_request_id().as_deref(),
        call_id,
        cause = "socket_limit",
        initiator = "gateway",
        max_sockets_per_key = live.settings.max_sockets_per_key,
        "live_session_end"
    );
    realtime_error(
        429,
        "Too many Realtime sockets are open for this key. Close one and connect again.",
        "realtime_socket_limit",
    )
}

/// `HandleDirectWebsocket`.
async fn direct(inbound: Inbound, model: String) -> Response {
    let Inbound {
        rt,
        live,
        principal,
        headers,
        ws,
    } = inbound;
    if !is_upgrade(&headers) {
        return upgrade_required(realtime_error(
            426,
            "WebSocket upgrade required",
            "websocket_upgrade_required",
        ));
    }
    let requested = requested_model(model);
    let model = LiveModel::direct(&requested);
    let secret_session = principal.secret.as_ref().map(|g| g.session.clone()).unwrap_or_default();
    if let Some(refusal) = refused_model(&principal, &requested) {
        return refusal;
    }
    let Some(slot) = live.sockets.take(&principal.key) else {
        principal.request.withdraw();
        return socket_limit(&live, None);
    };
    let mut reserved = match session::reserve(&rt, &principal.request, Events::Realtime, Some(&requested)) {
        Ok(reserved) => reserved,
        Err(response) => return *response,
    };
    let selection_headers = principal.selection_headers(&headers);
    let lease = match select_oauth(&rt, &principal, None, &model, &selection_headers, &[], None) {
        Ok(lease) => lease,
        Err(rejection) => return rejection.render(),
    };
    let credential = lease.credential().clone();
    let trace = trace(&credential);
    let traced = |response| with_trace(response, &trace);
    let target = LiveTarget {
        credential: &credential,
        cfg: principal.routing.view.config(),
        client: &selection_headers,
        session: header_session(&selection_headers, &[], None, ""),
        capture: Default::default(),
    };
    let upstream_model = model.upstream().unwrap_or_default();
    let meter = principal.meter(&rt, &credential, upstream_model);
    let connect = async {
        let mut upstream = model.dial(&rt, &target, &requested, &headers).await.map_err(|error| {
            Box::new(match model {
                LiveModel::Grok { .. } => grok_dial_failed(error),
                LiveModel::Codex(_) => dial_failed(error, direct_dial_failure),
            })
        })?;
        apply_session(&mut upstream, &secret_session, &meter).await?;
        Ok(upstream)
    };
    let upstream = match reserved.connect(&rt, &credential, connect).await {
        Ok(upstream) => upstream,
        Err(error) => return traced(*error),
    };
    let Some(ws) = ws.ok().filter(|_| acceptable_handshake(&headers)) else {
        return traced(bad_handshake());
    };
    let opened = Opened {
        rt: rt.clone(),
        settings: live.settings,
        events: Events::Realtime,
        upstream_model: upstream_model.to_owned(),
        credential: credential.clone(),
        call_id: None,
        facts: socket_facts(&principal, &headers, &requested, &lease),
        meter,
        hangup: CancellationToken::new(),
    };
    upgrade(ws, upstream, opened, reserved, move || drop((slot, lease)))
}

/// The refusal of a direct session with the model `requested`, by its client secret or its key.
fn refused_model(principal: &Principal, requested: &str) -> Option<Response> {
    if let Some(secret) = &principal.secret
        && LiveModel::direct(&secret.asked) != LiveModel::direct(requested)
    {
        return Some(realtime_error(
            403,
            "Realtime client secret is not valid for the requested model",
            "realtime_client_secret_scope_mismatch",
        ));
    }
    principal.refuse_model(requested)
}

fn requested_model(model: String) -> String {
    if model.is_empty() {
        live::DEFAULT_STANDARD_MODEL.to_owned()
    } else {
        model
    }
}

fn grok_dial_failed(error: DialError) -> Response {
    let status = error
        .response
        .as_ref()
        .map(|r| r.status)
        .or(error.status)
        .unwrap_or(502);
    let mut response = realtime_error(
        status,
        "Grok Realtime WebSocket upstream unavailable",
        dial_code(status),
    );
    if let Some(handshake) = error.response {
        copy_headers(response.headers_mut(), &handshake.headers, &HANDSHAKE_HEADERS);
    }
    response
}

fn direct_dial_failure(status: u16) -> Response {
    if matches!(status, 404 | 501) {
        return crate::http::errors::openai(
            501,
            "Direct Realtime WebSocket is not supported by the Codex OAuth upstream",
            "not_supported_error",
            None,
            Some("realtime_capability_not_supported"),
        );
    }
    realtime_error(
        status,
        "Codex Realtime WebSocket upstream unavailable",
        dial_code(status),
    )
}

fn dial_code(status: u16) -> &'static str {
    if status == 401 {
        "realtime_upstream_unauthorized"
    } else {
        "realtime_websocket_upstream_unavailable"
    }
}

async fn apply_session(
    upstream: &mut LiveSocket,
    secret_session: &[u8],
    meter: &session::Meter,
) -> Result<(), Box<Response>> {
    if meter.initially_limited || !secret_session.is_empty() {
        let secret_session = if secret_session.is_empty() {
            b"{}"
        } else {
            secret_session
        };
        let Ok(session) = live::session_update(secret_session) else {
            return Err(Box::new(crate::http::errors::openai(
                500,
                "Failed to apply Realtime client secret session",
                "server_error",
                None,
                Some("realtime_session_failed"),
            )));
        };
        let mut update = br#"{"type":"session.update","session":"#.to_vec();
        update.extend_from_slice(&ck_provider::json::compact(&session, true));
        update.push(b'}');
        meter.configure(&mut update);
        let update = String::from_utf8_lossy(&update).into_owned();
        if upstream.socket.send(up::Message::text(update)).await.is_err() {
            return Err(Box::new(realtime_error(
                502,
                "Failed to apply Realtime client secret session",
                "realtime_upstream_unavailable",
            )));
        }
    }
    Ok(())
}

/// A rejected or failed upstream dial (`handleSidebandDialError` and its direct twin): the
/// upstream's own 401 passes through with its body; anything else becomes `other(status)`.
fn dial_failed(error: DialError, other: impl FnOnce(u16) -> Response) -> Response {
    let Some(handshake) = error.response else {
        tracing::debug!(status = error.status, "codex live upstream dial failed");
        // Go `HTTPStatusFromErrorOr(errDial, 502)`: a local refusal keeps its status.
        return other(error.status.unwrap_or(502));
    };
    let mut response = if handshake.status == 401 {
        let mut headers = HeaderMap::new();
        if let Some(content_type) = handshake.headers.get(header::CONTENT_TYPE).filter(|v| !v.is_empty()) {
            headers.insert(header::CONTENT_TYPE, content_type.clone());
        }
        super::http::written(401, headers, handshake.body)
    } else {
        other(handshake.status)
    };
    copy_headers(response.headers_mut(), &handshake.headers, &HANDSHAKE_HEADERS);
    response
}

/// Completes the downstream upgrade with the upstream's subprotocol, then runs the live
/// session and `ended` once it is over.
fn upgrade(
    ws: WebSocketUpgrade,
    upstream: LiveSocket,
    opened: Opened,
    reserved: session::Reserved,
    ended: impl FnOnce() + Send + 'static,
) -> Response {
    let mut ws = ws
        .max_message_size(live::MAX_WS_MESSAGE)
        .max_frame_size(live::MAX_WS_MESSAGE);
    if let Some(protocol) = upstream.protocol.as_deref().and_then(|p| HeaderValue::from_str(p).ok()) {
        ws.set_selected_protocol(protocol);
    }
    let tracked = opened.rt.tasks.token();
    ws.on_upgrade(move |downstream| async move {
        let _tracked = tracked;
        session::run(opened, reserved, downstream, upstream).await;
        ended();
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bad_upgrade_keeps_the_version_and_returns_a_json_error() {
        let response = super::bad_handshake();
        assert_eq!(response.status(), 400);
        assert_eq!(response.headers()["sec-websocket-version"], "13");
        let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["type"], "invalid_request_error");
        let message = value["error"]["message"].as_str().unwrap();
        assert!(message.contains("Sec-WebSocket-Key"), "{message}");
    }

    #[test]
    fn upgrade_detection_and_subprotocols_follow_gorilla() {
        let mut headers = HeaderMap::new();
        assert!(!is_upgrade(&headers));
        headers.insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
        assert!(!is_upgrade(&headers));
        headers.insert(header::UPGRADE, "WebSocket".parse().unwrap());
        assert!(is_upgrade(&headers));
        headers.insert(
            header::SEC_WEBSOCKET_PROTOCOL,
            " realtime , openai-insecure-api-key.x ".parse().unwrap(),
        );
        headers.append(header::SEC_WEBSOCKET_PROTOCOL, "ignored".parse().unwrap());
        assert_eq!(subprotocols(&headers), ["realtime", "openai-insecure-api-key.x"]);
    }
}
