use super::calls::Call;
use super::http::{HANDSHAKE_HEADERS, ReadError, copy_headers, header_text, path_call_id, read_limited, written};
use super::{Live, Principal, header_session, live_error, realtime_error, select_oauth, trace, with_trace};
use crate::Runtime;
use crate::observability::capture::dispatcher::{
    Snapshot,
    realtime::{Invocation, RealtimeAttempt},
};
use axum::body::Body;
use axum::http::{HeaderMap, header};
use axum::response::Response;
use axum::{
    Extension,
    extract::{Path, State, rejection::PathRejection},
};
use bytes::Bytes;
use ck_provider::codex_live::{self as live, LiveTarget};
use std::sync::Arc;

/// `HandleHangup`: forwards to the upstream with the call's credential and forgets the
/// call when the upstream accepts.
pub(super) async fn hangup(
    State(rt): State<Arc<Runtime>>,
    Extension(live_state): Extension<Arc<Live>>,
    Extension(principal): Extension<Principal>,
    snapshot: Option<Extension<Snapshot>>,
    path: Result<Path<String>, PathRejection>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(call_id) = path_call_id(path).filter(|id| live::valid_call_id(id)) else {
        return realtime_error(
            400,
            "Invalid Realtime call ID",
            "invalid_request_error",
            "invalid_call_id",
        );
    };
    let Some(stored) = live_state.calls.peek(&call_id) else {
        return realtime_error(
            404,
            "Realtime call not found",
            "invalid_request_error",
            "realtime_call_not_found",
        );
    };
    if !stored.owner_key.is_empty()
        && (principal.key != stored.owner_key || principal.provider != stored.owner_provider)
    {
        return realtime_error(
            403,
            "Realtime call belongs to another API principal",
            "invalid_request_error",
            "realtime_call_scope_mismatch",
        );
    }
    let selection_headers = principal.selection_headers(&headers);
    // Go: a pick pinned to the call's credential that ends with this request.
    let lease = match select_oauth(
        &rt,
        &principal.routing,
        Some(&stored.auth_id),
        &selection_headers,
        &[],
        Some(&call_id),
    ) {
        Ok(lease) => lease,
        Err(rejection) => return rejection.render(true),
    };
    let credential = lease.credential().clone();
    let trace = trace(&credential);
    let traced = |response| with_trace(response, &trace);
    let body = match hangup_body(body).await {
        Ok(body) => body,
        Err(error) => return traced(*error),
    };
    let result = post_hangup(
        &rt,
        &stored,
        &credential,
        &principal,
        snapshot.map(|s| s.0),
        &headers,
        &selection_headers,
        body,
    )
    .await;
    drop(lease);
    let (status, response) = match result {
        Ok(result) => result,
        Err(error) => return traced(*error),
    };
    if (200..300).contains(&status) {
        live_state.calls.complete(&stored, "client_hangup");
    }
    traced(response)
}

async fn post_hangup(
    rt: &Runtime,
    stored: &Call,
    credential: &Arc<ck_provider::credential::Credential>,
    principal: &Principal,
    snapshot: Option<Snapshot>,
    headers: &HeaderMap,
    selection_headers: &HeaderMap,
    body: Vec<u8>,
) -> Result<(u16, Response), Box<Response>> {
    let call_id = &stored.call_id;
    let mut upstream_headers = live::protocol_headers(headers);
    let content_type = header_text(headers, header::CONTENT_TYPE);
    let content_type = String::from_utf8_lossy(ck_provider::gostr::trim_space(content_type.as_bytes())).into_owned();
    if !content_type.is_empty() {
        upstream_headers.push(("Content-Type".into(), content_type));
    }
    let target = LiveTarget {
        credential,
        cfg: principal.routing.view.config(),
        client: selection_headers,
        session: header_session(selection_headers, &[], Some(call_id), &stored.session_id),
        capture: Default::default(),
    };
    let url = format!(
        "{}/realtime/calls/{call_id}/hangup",
        live::http_base(&rt.executors.codex.live_endpoints().api_base)
    );
    if !rt.store.can_dispatch(credential) {
        return Err(Box::new(live_error(true, 503, "auth_not_found: no auth available")));
    }
    let observation = RealtimeAttempt::start(
        rt,
        snapshot,
        &principal.routing,
        credential,
        headers,
        Invocation::PinnedHangup,
    );
    let posted = rt
        .executors
        .codex
        .live_post(&target, &url, upstream_headers, Bytes::from(body))
        .await;
    let upstream = match posted {
        Ok(upstream) => upstream,
        Err(e) => {
            let status = if e.status == 0 { 502 } else { e.status };
            return Err(Box::new(realtime_error(
                status,
                &String::from_utf8_lossy(&e.body),
                "api_error",
                "realtime_upstream_unavailable",
            )));
        }
    };
    let status = upstream.status;
    let mut response_headers = HeaderMap::new();
    if let Some(content_type) = upstream.headers.get(header::CONTENT_TYPE).filter(|v| !v.is_empty()) {
        response_headers.insert(header::CONTENT_TYPE, content_type.clone());
    }
    copy_headers(&mut response_headers, &upstream.headers, &HANDSHAKE_HEADERS);
    let (data, read_error) = live::read_limited(upstream).await;
    if read_error.is_some() {
        return Err(Box::new(realtime_error(
            502,
            "Failed to read Realtime hangup response",
            "api_error",
            "realtime_upstream_unavailable",
        )));
    }
    let observation = observation.filter(|_| (200..300).contains(&status));
    Ok((
        status,
        RealtimeAttempt::response(observation, rt, written(status, response_headers, data)),
    ))
}

async fn hangup_body(body: Body) -> Result<Vec<u8>, Box<Response>> {
    read_limited(body, live::MAX_BODY).await.map_err(|error| {
        Box::new(match error {
            ReadError::TooLarge => realtime_error(
                400,
                "Codex live request body too large",
                "invalid_request_error",
                "invalid_request",
            ),
            ReadError::Read(error, status) => realtime_error(
                status,
                &format!("failed to read Codex live request: {error}"),
                "invalid_request_error",
                "invalid_request",
            ),
        })
    })
}
