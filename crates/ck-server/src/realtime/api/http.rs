//! Call negotiation (`Handler.Handle`), hangup (`HandleHangup`) and the capability
//! stubs (capabilities.go).
//!
//! A WebRTC call terminates on the media relay; without one it answers 501. A stored call's
//! `oai-events` data channel runs as a live session ([`super::session::run_call`]), whose end
//! closes the call and both media peers.

use std::sync::Arc;

use crate::observability::capture::dispatcher::{
    Snapshot,
    realtime::{Invocation, RealtimeAttempt},
};
use axum::Extension;
use axum::body::Body;
use axum::extract::rejection::PathRejection;
use axum::extract::{OriginalUri, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use ck_provider::codex_live::{self as live, BodyError, LiveTarget, ShapeError};
use futures_util::StreamExt;

use super::calls::Call;
use super::relay::MediaSession;
use super::session::{self, Opened};
use super::{
    Live, Principal, header_session, live_error, panic_response, realtime_error, select_oauth, trace, with_trace,
};
use crate::runtime::state::Runtime;

pub(super) enum ReadError {
    TooLarge,
    /// The read failed; the status is 413 at `server.max-request-body-bytes`
    /// (Go `HTTPStatusFromErrorOr(err, 400)`), else 400.
    Read(String, u16),
}

/// `io.ReadAll(io.LimitReader(body, limit+1))`: more than `limit` bytes is too large.
pub(super) async fn read_limited(body: Body, limit: usize) -> Result<Vec<u8>, ReadError> {
    let mut stream = body.into_data_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            let status = if crate::http::body_limit::is_too_large(&e) {
                413
            } else {
                400
            };
            ReadError::Read(e.to_string(), status)
        })?;
        if out.len() + chunk.len() > limit {
            return Err(ReadError::TooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// `c.GetHeader`: the first value.
pub(super) fn header_text(headers: &HeaderMap, name: impl header::AsHeaderName) -> String {
    headers
        .get(name)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default()
}

/// `callResponseHeaders`: the upstream headers a live response may carry.
const CALL_RESPONSE_HEADERS: [&str; 5] = [
    "content-type",
    "location",
    "retry-after",
    "x-request-id",
    "openai-request-id",
];

/// `copyRealtimeHandshakeHeaders`.
pub(super) const HANDSHAKE_HEADERS: [&str; 3] = ["retry-after", "x-request-id", "openai-request-id"];

pub(super) fn copy_headers(to: &mut HeaderMap, from: &HeaderMap, names: &[&'static str]) {
    for name in names {
        for value in from.get_all(*name) {
            to.append(HeaderName::from_static(name), value.clone());
        }
    }
}

/// A handler's body written the way Go's server does: a missing Content-Type is
/// sniffed from a non-empty body (`http.DetectContentType`).
pub(super) fn written(status: u16, headers: HeaderMap, body: Vec<u8>) -> Response {
    tracked(status, headers, body, None)
}

mod tracked_response;
use tracked_response::tracked;
#[cfg(test)]
use tracked_response::{TrackedBody, sniff};

/// `Handler.Handle`: `POST /v1/live`, `/v1/realtime` and `/v1/realtime/calls`.
pub(super) async fn call(
    State(rt): State<Arc<Runtime>>,
    Extension(live_state): Extension<Arc<Live>>,
    Extension(principal): Extension<Principal>,
    Extension(super::CallRelay(relay)): Extension<super::CallRelay>,
    snapshot: Option<Extension<Snapshot>>,
    route: Option<Extension<super::OfferRoute>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let realtime = uri.path().starts_with("/v1/realtime");
    let fail = |status, message: &str| live_error(realtime, status, message);
    let body = match read_limited(body, live::MAX_BODY).await {
        Ok(body) => body,
        Err(ReadError::TooLarge) => return fail(413, "Codex live request body too large"),
        Err(ReadError::Read(e, status)) => return fail(status, &format!("failed to read Codex live request: {e}")),
    };
    let secret_session = principal
        .secret
        .as_ref()
        .map(|g| g.session.as_slice())
        .unwrap_or_default();
    let shaped = live::prepare(&body, &header_text(&headers, header::CONTENT_TYPE))
        .and_then(|call| live::apply_client_secret(call, secret_session))
        .and_then(|call| {
            let requested = call.model.clone();
            live::rewrite_model(call).map(|(call, carrier)| (requested, call, carrier))
        });
    let (requested, call, carrier) = match shaped {
        Ok(shaped) => shaped,
        Err(ShapeError::Invalid(message)) => return fail(400, &message),
        Err(ShapeError::NilMap) => return panic_response(),
    };
    let relay = match relay {
        Ok(Some(relay)) => relay,
        Ok(None) => return no_relay(realtime),
        Err(message) => return fail(503, &message),
    };
    let selection_headers = principal.selection_headers(&headers);
    let lease = match select_oauth(&rt, &principal.routing, None, &selection_headers, &body, None) {
        Ok(lease) => lease,
        Err(rejection) => return rejection.render(realtime),
    };
    dispatch_call(
        CallRequest {
            observation: snapshot.zip(route).map(|(s, r)| (s.0, r.0)),
            carrier,
            rt,
            live_state,
            principal,
            uri,
            headers,
            requested,
            call,
        },
        relay,
        lease,
        body,
    )
    .await
}

struct CallRequest {
    observation: Option<(Snapshot, super::OfferRoute)>,
    carrier: live::ModelCarrier,
    rt: Arc<Runtime>,
    live_state: Arc<Live>,
    principal: Principal,
    uri: axum::http::Uri,
    headers: HeaderMap,
    requested: String,
    call: live::Call,
}

impl CallRequest {
    fn at_dispatch(
        &self,
        credential: &Arc<ck_provider::credential::Credential>,
        carrier: live::ModelCarrier,
    ) -> Option<RealtimeAttempt> {
        let (snapshot, route) = self.observation?;
        RealtimeAttempt::start(
            &self.rt,
            Some(snapshot),
            &self.principal.routing,
            credential,
            &self.headers,
            Invocation::Offer {
                route,
                model_bytes: self.call.model.len(),
                carrier,
            },
        )
    }
}

async fn dispatch_call(
    request: CallRequest,
    relay: Arc<dyn super::relay::MediaRelay>,
    lease: crate::flow::Lease,
    body: Vec<u8>,
) -> Response {
    let CallRequest {
        rt,
        principal,
        headers,
        call,
        ..
    } = &request;
    let realtime = request.uri.path().starts_with("/v1/realtime");
    let fail = |status, message: &str| live_error(realtime, status, message);
    let cfg = principal.routing.view.config();
    let selection_headers = principal.selection_headers(headers);
    let credential = lease.credential().clone();
    let selection = lease.selection_description();
    // The media session and the lease, released unless the call keeps them.
    let mut held = Held {
        media: None,
        lease: Some(lease),
    };
    let trace = trace(&credential);
    let traced = |response| with_trace(response, &trace);
    let (media, upstream_offer) = match setup_media(&relay, &mut held, &credential, cfg, call).await {
        Ok(setup) => setup,
        Err(error) => return traced(fail(error.status, &error.message)),
    };
    let (upstream_body, upstream_content_type, carrier) =
        match live::replace_sdp(&call.body, &call.content_type, &upstream_offer, request.carrier) {
            Ok(replaced) => replaced,
            Err(ShapeError::Invalid(message)) => return traced(fail(400, &message)),
            Err(ShapeError::NilMap) => return traced(panic_response()),
        };
    let session_id = super::session_id(&selection_headers, &body);
    let mut upstream_headers = live::protocol_headers(headers);
    upstream_headers.push(("Content-Type".into(), upstream_content_type));
    let target = LiveTarget {
        credential: &credential,
        cfg,
        client: &selection_headers,
        session: header_session(&selection_headers, &body, None, ""),
        capture: Default::default(),
    };
    let call_url = rt.executors.codex.live_endpoints().call_url.clone();
    if !rt.store.can_dispatch(&credential) {
        return traced(fail(503, "auth_not_found: no auth available"));
    }
    let observation = request.at_dispatch(&credential, carrier);
    let posted = rt
        .executors
        .codex
        .live_post(&target, &call_url, upstream_headers, Bytes::from(upstream_body))
        .await;
    let upstream = match posted {
        Ok(upstream) => upstream,
        Err(e) => {
            let status = if e.status == 0 { 502 } else { e.status };
            return traced(fail(status, &String::from_utf8_lossy(&e.body)));
        }
    };
    let answer = match read_call_answer(upstream).await {
        Ok(answer) => answer,
        Err(message) => return traced(fail(502, message)),
    };
    traced(
        finish_call(
            request,
            media,
            held,
            answer,
            session_id,
            credential,
            selection,
            observation,
        )
        .await,
    )
}

async fn setup_media(
    relay: &Arc<dyn super::relay::MediaRelay>,
    held: &mut Held,
    credential: &ck_provider::credential::Credential,
    cfg: &ck_config::Config,
    call: &live::Call,
) -> super::relay::NewSession {
    let offer = match live::request_sdp(&call.body, &call.content_type) {
        Ok(offer) => offer,
        Err(message) => return Err(super::relay::RelayError { status: 400, message }),
    };
    let route = super::relay::Route {
        proxy_url: ck_provider::proxy::Proxy::effective_url(credential, cfg),
        credential: media_credential_name(credential),
        auth_index: ck_provider::credentials::auth_index(credential),
    };
    // Setup shares the lease: if this request goes away mid-setup, the relay keeps it
    // until the half-built session finished closing.
    let shared_lease = Arc::new(std::sync::Mutex::new(held.lease.take()));
    let created = relay.new_session(offer, route, Box::new(shared_lease.clone())).await;
    held.lease = shared_lease
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let (media, upstream_offer) = match created {
        Ok(created) => created,
        Err(e) => return Err(e),
    };
    held.media = Some(media.clone());
    Ok((media, upstream_offer))
}

struct CallAnswer {
    status: u16,
    response_headers: HeaderMap,
    location: String,
    upstream_content_type: String,
    data: Vec<u8>,
}

async fn read_call_answer(upstream: ck_provider::proxy::Upstream) -> Result<CallAnswer, &'static str> {
    let status = upstream.status;
    let mut response_headers = HeaderMap::new();
    copy_headers(&mut response_headers, &upstream.headers, &CALL_RESPONSE_HEADERS);
    let location = header_text(&upstream.headers, header::LOCATION);
    let upstream_content_type = header_text(&upstream.headers, header::CONTENT_TYPE);
    let (data, read_error) = live::read_limited(upstream).await;
    if let Some(error) = read_error {
        let message = match error {
            BodyError::TooLarge => "Codex live response body too large",
            BodyError::Read(_) => "Failed to read Codex live response",
        };
        return Err(message);
    }
    Ok(CallAnswer {
        status,
        response_headers,
        location,
        upstream_content_type,
        data,
    })
}

async fn finish_call(
    request: CallRequest,
    media: Arc<dyn MediaSession>,
    mut held: Held,
    answer: CallAnswer,
    session_id: String,
    credential: Arc<ck_provider::credential::Credential>,
    selection: (&'static str, String),
    observation: Option<RealtimeAttempt>,
) -> Response {
    let CallRequest {
        live_state,
        principal,
        uri,
        ..
    } = &request;
    let CallAnswer {
        status,
        mut response_headers,
        location,
        upstream_content_type,
        mut data,
    } = answer;
    let realtime = uri.path().starts_with("/v1/realtime");
    let fail = |status, message: &str| live_error(realtime, status, message);
    let success = (200..300).contains(&status);
    let mut on_failure: Option<Box<dyn FnOnce() + Send>> = None;
    if success {
        let call_id = live::call_id_from_location(&location);
        if call_id.is_empty() {
            return fail(502, "Codex live response is missing a valid call ID");
        }
        media.set_call_id(&call_id);
        if realtime && let Ok(value) = HeaderValue::from_str(&format!("/v1/realtime/calls/{call_id}")) {
            response_headers.insert(header::LOCATION, value);
        }
        let answer = match live::response_sdp(&data, &upstream_content_type) {
            Ok(answer) => answer,
            Err(message) => return fail(502, &message),
        };
        match media.accept_upstream_answer(answer).await {
            Ok(downstream) => data = downstream.into_bytes(),
            Err(e) => return fail(e.status, &e.message),
        }
        response_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/sdp"));
        let stored = live_state.calls.put(
            &call_id,
            Call {
                auth_id: credential.id.clone(),
                session_id,
                owner_key: principal.key.clone(),
                owner_provider: principal.provider.clone(),
                secret_principal: principal
                    .secret
                    .as_ref()
                    .map(|g| g.principal.clone())
                    .unwrap_or_default(),
                media: Some(media.clone()),
                ..Call::default()
            },
        );
        if let Some(stored) = stored {
            held.media = None;
            // The data channel session ending, or the answer never reaching the client, ends
            // the call; weak, so the call can drop.
            let calls = Arc::downgrade(&live_state.calls);
            let (id, token) = (stored.call_id.clone(), stored.token);
            start_call_channel(&request, &stored, media, credential, selection);
            on_failure = Some(Box::new(move || {
                if let Some(calls) = calls.upgrade() {
                    calls.complete_token(&id, token, "response_write_failed");
                }
            }));
        }
    }
    let retained = on_failure.is_some();
    let response = tracked(status, response_headers, data, on_failure);
    RealtimeAttempt::call_answer(observation, &request.rt, status, retained, response)
}

fn start_call_channel(
    request: &CallRequest,
    stored: &Call,
    media: Arc<dyn MediaSession>,
    credential: Arc<ck_provider::credential::Credential>,
    selection: (&'static str, String),
) {
    let CallRequest {
        rt,
        live_state,
        principal,
        uri,
        headers,
        requested,
        call,
        ..
    } = request;
    let calls = Arc::downgrade(&live_state.calls);
    let (id, token) = (stored.call_id.clone(), stored.token);
    if let Some(events) = media.events() {
        let opened = Opened {
            rt: rt.clone(),
            settings: live_state.settings,
            events: ck_translate::realtime::Events::Realtime,
            model: Some(requested.clone()),
            upstream_model: call.model.clone(),
            credential: credential.clone(),
            call_id: Some(id.clone()),
            facts: principal.facts(headers, axum::http::Method::POST, uri.path(), requested, selection),
            hangup: stored.ended.clone(),
        };

        rt.tasks.spawn(async move {
            let cause = session::run_call(opened, events, &*media).await;
            if let Some(calls) = calls.upgrade() {
                calls.complete_token(&id, token, cause);
            }
        });
    }
}

/// What a live call request holds until the call keeps it: the media session, closed
/// with `request_not_retained`, and the credential lease, released once that close
/// finished (Go's deferred `CloseWithReason`, then the deferred selection `End`).
struct Held {
    media: Option<Arc<dyn super::relay::MediaSession>>,
    lease: Option<crate::flow::Lease>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let lease = self.lease.take();
        match self.media.take() {
            Some(session) => {
                session.close("request_not_retained");
                session.after_close(Box::new(move || drop(lease)));
            }
            None => drop(lease),
        }
    }
}

/// `mediaCredentialName`: a log-safe name for the credential (label, file name, index).
fn media_credential_name(credential: &ck_provider::credential::Credential) -> String {
    let label = credential.label.trim();
    if !label.is_empty() {
        return label.to_owned();
    }
    if let ck_provider::credential::Source::File(path) = &credential.source
        && let Some(name) = path.file_name().map(|n| n.to_string_lossy().trim().to_owned())
        && !name.is_empty()
    {
        return name;
    }
    ck_provider::credentials::auth_index(credential)
}

/// The call ID path parameter, trimmed; `None` when it cannot be decoded.
pub(super) fn path_call_id(path: Result<Path<String>, PathRejection>) -> Option<String> {
    path.ok()
        .map(|Path(id)| ck_provider::gostr::trim_space(id.as_bytes()).to_owned())
        .and_then(|id| String::from_utf8(id).ok())
}

fn no_relay(realtime: bool) -> Response {
    const MESSAGE: &str = "WebRTC calls are not available on this server; connect over the Realtime WebSocket instead";
    if realtime {
        realtime_error(501, MESSAGE, "not_supported_error", "realtime_capability_not_supported")
    } else {
        live_error(false, 501, MESSAGE)
    }
}

/// `writeCapabilityNotSupported`.
fn not_supported(capability: &str) -> Response {
    realtime_error(
        501,
        &format!("{capability} are not supported by the ChatGPT/Codex OAuth upstream"),
        "not_supported_error",
        "realtime_capability_not_supported",
    )
}

pub(super) async fn translation() -> Response {
    not_supported("Realtime translation sessions")
}

pub(super) async fn transcription() -> Response {
    not_supported("Realtime transcription-only sessions")
}

/// `HandleSIPControl`: the action is the last path segment.
pub(super) async fn sip(OriginalUri(uri): OriginalUri) -> Response {
    let action = uri
        .path()
        .trim_matches('/')
        .rsplit('/')
        .next()
        .filter(|a| !a.trim().is_empty())
        .unwrap_or("control");
    not_supported(&format!("Realtime SIP {action}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_body_reports_only_bodies_that_never_left() {
        use http_body::Body as _;
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = || -> Option<Box<dyn FnOnce() + Send>> {
            let fired = fired.clone();
            Some(Box::new(move || {
                fired.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }))
        };
        drop(TrackedBody::new(b"v=0".to_vec(), hook()));
        assert_eq!(fired.load(std::sync::atomic::Ordering::SeqCst), 1, "dropped unsent");
        let mut sent = TrackedBody::new(b"v=0".to_vec(), hook());
        assert_eq!(sent.size_hint().exact(), Some(3));
        let waker = futures_util::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        let frame = std::pin::Pin::new(&mut sent).poll_frame(&mut cx);
        assert!(matches!(frame, std::task::Poll::Ready(Some(Ok(_)))));
        assert!(sent.is_end_stream());
        drop(sent);
        assert_eq!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "taken frames are not failures"
        );
        drop(TrackedBody::new(Vec::new(), hook()));
        assert_eq!(
            fired.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "empty bodies cannot fail"
        );
        let big = TrackedBody::new(vec![b'a'; 2049], None);
        assert_eq!(big.size_hint().exact(), None, "past 2048 bytes Go chunks");
        assert_eq!(TrackedBody::new(vec![b'a'; 2048], None).size_hint().exact(), Some(2048));
    }

    /// Values from Go 1.26 `http.DetectContentType`.
    #[test]
    fn sniff_matches_go_for_live_bodies() {
        assert_eq!(
            sniff(b"v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\n"),
            "text/plain; charset=utf-8"
        );
        assert_eq!(sniff(br#"{"sdp":"v=0"}"#), "text/plain; charset=utf-8");
        assert_eq!(sniff(b"  <html><body>x"), "text/html; charset=utf-8");
        assert_eq!(sniff(b"<htmlx"), "text/plain; charset=utf-8");
        assert_eq!(sniff(b"<?xml version"), "text/xml; charset=utf-8");
        assert_eq!(sniff(b"a\x00b"), "application/octet-stream");
        assert_eq!(sniff(b"\xEF\xBB\xBFx"), "text/plain; charset=utf-8");
    }
}

/// Go live_test.go's relay cases (`TestHandlerRelaysWebRTCMediaSDP`,
/// `TestHandlerClosesUnretainedMediaSession`) with a fake relay, and the call's data channel
/// as a live session.
#[cfg(test)]
#[path = "http_relay_tests.rs"]
mod relay_tests;
