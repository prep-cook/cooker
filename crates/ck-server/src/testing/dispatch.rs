//! One model request on a chosen credential, against an upstream on loopback.

use std::sync::{Arc, Mutex};

use ck_provider::codec::event::{Direction, Identity, LocalId};
use ck_provider::codec::{ClientCapability, Operation, RequestIngress as _};
use ck_provider::types::{Attempt, Client, Request, ResponseReaders};

/// A local upstream that answers 418 and records each request's `authorization`, or its body
/// where it has none.
pub(crate) async fn recording_upstream() -> (String, Arc<Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let sent = Arc::new(Mutex::new(Vec::new()));
    let captured = sent.clone();
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
        let captured = captured.clone();
        async move {
            let proof = match headers.get("authorization") {
                Some(value) => value.to_str().unwrap().to_owned(),
                None => String::from_utf8_lossy(&body).into_owned(),
            };
            captured.lock().unwrap().push(proof);
            (axum::http::StatusCode::IM_A_TEAPOT, "local mock received request")
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, sent, server)
}

/// Sends a non-streaming Responses request for `model` from no particular caller on
/// `credential` and returns the upstream's refusal.
pub(crate) async fn refused_dispatch(
    rt: &crate::runtime::state::Runtime,
    credential: &ck_provider::credential::Credential,
    model: &str,
) -> ck_provider::exec::ExecError {
    // A Messages upstream needs the limit.
    let body = serde_json::json!({"model": model, "input": "private local mock", "max_output_tokens": 16}).to_string();
    let body = body.as_bytes();
    let identity = |direction| Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction,
    };
    let (cfg, headers) = (rt.config(), axum::http::HeaderMap::new());
    let (attempt, caller) = (
        Attempt {
            credential,
            cfg: &cfg,
            model,
            headers: &headers,
            resolved_model: None,
            identity: identity(Direction::Response),
        },
        ck_provider::exec::Caller {
            principal: String::new(),
            source: "authorization",
            provider: String::new(),
        },
    );
    let store = &*rt.streams;
    let mut upload = store.create().unwrap();
    let from = identity(Direction::Request);
    let mut ingress =
        ck_translate::responses::request::Ingress::new(&mut upload, store, from, Operation::Generate, 1 << 16).unwrap();
    ingress.advance(&mut upload, body).unwrap();
    let client = ingress.finish(&mut upload, &ClientCapability).unwrap();
    let usage = Default::default();
    let mut request = Request::new(
        rt.executors.refence_client(&attempt, client.view(), body).unwrap(),
        Client {
            caller: &caller,
            headers: &headers,
            route: "/v1/responses",
            alt: None,
            streaming: None,
            session: None,
            execution_session: None,
            derived_session: None,
            usage: &usage,
            original: body,
        },
    );
    let response = store.create_dependent(&upload).unwrap();
    let reader = || store.reader(response.id(), 0).unwrap();
    let readers = ResponseReaders {
        producer: reader(),
        ingress: reader(),
    };
    let started = rt
        .executors
        .start(&attempt, &mut request, &mut upload, response, readers);
    started.await.err().expect("the local mock refuses every request")
}
