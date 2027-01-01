//! Expiry and scope through the actual router, with an injected retention clock.
use super::*;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tower::ServiceExt;

struct Server {
    rt: Arc<Runtime>,
    clock: Arc<ck_stream::ManualClock>,
    sent: Arc<AtomicUsize>,
    upstream: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Server {
    async fn new(headers: u32) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let sent = Arc::<AtomicUsize>::default();
        let count = sent.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::Relaxed);
                    axum::Json(json!({"id":"upstream-private","object":"chat.completion","model":"model-a",
                        "created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}]}))
                }
            }),
        );
        let app = app.route(
            "/v1/responses/compact",
            axum::routing::post(|| async {
                axum::Json(json!({"id":"c","object":"response.compaction","output":[],
                    "usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7}}))
            }),
        );
        let upstream = tokio::spawn(axum::serve(listener, app).into_future());
        let text = format!(
            "access: {{api-keys: [client, other]}}\napi-keys:\n  openai-compatibility:\n    - name: upstream\n      base-url: http://{address}/v1\n      keys: [{{api-key: dummy-local}}]\n      models: [{{name: model-a, alias: fast}}]\n"
        );
        let mut config = ck_stream::Config::from_environment().unwrap();
        config.header_slots = headers;
        let clock = Arc::new(ck_stream::ManualClock::default());
        let streams = Store::with_clock(config, clock.clone()).unwrap();
        let rt = crate::testing::runtime_with_streams(&text, streams).await;
        Self {
            rt,
            clock,
            sent,
            upstream,
        }
    }

    async fn call(&self, method: &str, path: &str, auth: (&str, &str), body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(auth.0, auth.1)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = crate::router(self.rt.clone()).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|e| panic!("{status}: {e}: {}", String::from_utf8_lossy(&bytes))),
        )
    }

    async fn turn(&self, previous: Option<&str>) -> String {
        let mut body = json!({"model":"fast","input":"next"});
        if let Some(previous) = previous {
            body["previous_response_id"] = json!(previous);
        }
        let (status, body) = self.call("POST", "/v1/responses", AUTH, body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.upstream.abort();
    }
}
const AUTH: (&str, &str) = ("authorization", "Bearer client");

#[tokio::test]
async fn an_idle_turn_expires_and_belongs_to_its_client_key() {
    let server = Server::new(16).await;
    let first = server.turn(None).await;
    let path = format!("/v1/responses/{first}");
    let elsewhere = server.call("GET", &path, ("x-api-key", "client"), Value::Null).await;
    assert_eq!(elsewhere.0, StatusCode::OK, "the same key in another header");
    let wrong = server.call("GET", &path, ("x-api-key", "other"), Value::Null).await;
    let unknown = server.call("GET", "/v1/responses/unknown", AUTH, Value::Null).await;
    assert_eq!(wrong, unknown);
    assert_eq!(wrong.0, StatusCode::NOT_FOUND);
    server.clock.advance(Duration::from_secs(59 * 60));
    let second = server.turn(Some(&first)).await;
    server.clock.advance(Duration::from_secs(61 * 60));
    server.rt.streams.tick().unwrap();
    let (status, _) = server
        .call("GET", &format!("/v1/responses/{second}"), AUTH, Value::Null)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, refused) = server
        .call(
            "POST",
            "/v1/responses",
            AUTH,
            json!({"model":"fast","input":"again","previous_response_id":second}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["error"]["code"], "previous_response_not_found");
    assert_eq!(server.sent.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn a_key_that_gets_the_id_of_a_removed_one_reads_none_of_its_responses() {
    let server = Server::new(16).await;
    let first = server.turn(None).await;
    // `client` is gone and `later` has its id, as an import may give it.
    let mut config = (*server.rt.config()).clone();
    config.client_keys[0].key = "later".into();
    assert!(server.rt.publish_config(config));
    let later = ("authorization", "Bearer later");
    let (status, _) = server
        .call("GET", &format!("/v1/responses/{first}"), later, Value::Null)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body = json!({"model":"fast","input":"again","previous_response_id":first});
    let (status, refused) = server.call("POST", "/v1/responses", later, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"]["code"], "previous_response_not_found");
    assert_eq!(server.sent.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn eviction_keeps_the_new_turn_but_refuses_the_first() {
    let server = Server::new(4).await;
    let first = server.turn(None).await;
    let mut last = first.clone();
    for _ in 1..10 {
        last = server.turn(Some(&last)).await;
    }
    let (status, _) = server
        .call("GET", &format!("/v1/responses/{last}"), AUTH, Value::Null)
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, refused) = server
        .call(
            "POST",
            "/v1/responses",
            AUTH,
            json!({"model":"fast","input":"again","previous_response_id":first}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(refused["error"]["code"], "previous_response_not_found");
    assert_eq!(server.sent.load(Ordering::Relaxed), 10);
}

#[tokio::test]
async fn a_stored_response_retries_after_metadata_pressure() {
    let server = Server::new(131_072).await;
    let id = server.turn(None).await;
    let path = format!("/v1/responses/{id}");
    let owner = HistoryScope::Key(Sha256::digest(b"client").into());
    let stored = server
        .rt
        .responses
        .lookup(&owner, ResponseId::parse(&id).unwrap(), None)
        .unwrap();
    let store = &server.rt.streams;
    let _reader = store.reader(stored.streams.response.id(), 0).unwrap();
    // Fill the shared budget without evicting the turn or depending on its size.
    let mut held = Vec::new();
    let mut bytes = store.limits().max_metadata_bytes;
    while bytes > 0 {
        let mut writer = store.create().unwrap();
        match writer.reserve_metadata(bytes) {
            Ok(permit) => held.push((writer, permit)),
            Err(ck_stream::Error::StoreFull) => bytes /= 2,
            Err(error) => panic!("{error}"),
        }
    }
    let request = Request::get(&path).header(AUTH.0, AUTH.1).body(Body::empty()).unwrap();
    let response = crate::router(server.rt.clone()).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "1");
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "server_busy");
    drop(held);
    let (status, body) = server.call("GET", &path, AUTH, Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], id);
}

#[tokio::test]
async fn stored_compaction_is_not_a_background_turn() {
    let server = Server::new(16).await;
    let body = json!({"model":"fast","input":"hi","background":true});
    let (status, created) = server.call("POST", "/v1/responses/compact", AUTH, body).await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_ne!(created["background"], true);
    let path = format!("/v1/responses/{}", created["id"].as_str().unwrap());
    let (status, stored) = server.call("GET", &path, AUTH, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{stored}");
    let (cancel, _) = server.call("POST", &format!("{path}/cancel"), AUTH, Value::Null).await;
    assert_eq!((stored["background"] == true, cancel), (false, StatusCode::BAD_REQUEST));
}

#[test]
fn a_socket_turn_that_asks_for_background_is_stored_as_foreground() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(ck_stream::Config::new(dir.path().join("pool"))).unwrap();
    let mut upload = store.create().unwrap();
    let body = br#"{"x_ck":{"provider_parameters":{"responses":{"background":true}}}}"#;
    let mut source = codec::source::Source::new(&mut upload).unwrap();
    source.push_bytes(&mut upload, body).unwrap();
    let request = OwnedRequest {
        document: Document::parse(&mut upload, source, body.len() as u64).unwrap(),
        media: codec::media::Registry::new(&mut upload).unwrap(),
        operation: Operation::Generate,
    };
    let x = request.document.required(request.document.root(), "x_ck").unwrap();
    let config = ck_config::Config::default();
    let socket = new_turn(&request, x, true, &config).unwrap();
    assert!(socket.stored);
    assert!(!socket.background);
    assert!(matches!(new_turn(&request, x, false, &config), Ok(turn) if turn.background));
}

#[test]
fn stored_response_over_its_limit_is_final() {
    let response = retrieval_error(ck_stream::Error::StorageExhausted.into());
    assert_eq!(response.status(), 413);
    assert!(!response.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn a_storage_refusal_blames_no_parameter() {
    let response = Refused::Storage.response();
    assert_eq!(response.status(), 503);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["param"], Value::Null);
    assert_eq!(body["error"]["code"], "stream.storage_exhausted");
}

#[test]
fn scattered_record_over_its_exchange_limit_is_final() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(ck_stream::Config::new(dir.path().join("pool"))).unwrap();
    let mut stored = store.create().unwrap();
    let mut other = store.create().unwrap();
    stored.append(b"a").unwrap();
    other.append(b"b").unwrap();
    let record = stored.append(&vec![0; ck_stream::FRAME_BYTES]).unwrap();
    stored.finish(ck_stream::Terminal::Done);
    let mut reader = store.reader(stored.id(), 1).unwrap();
    let mut own = stored.allocator();
    let mut held = Vec::new();
    let mut step = store.limits().max_metadata_bytes;
    while step > 0 {
        match own.reserve_metadata(step) {
            Ok(permit) => held.push(permit),
            Err(_) => step /= 2,
        }
    }
    // The request reads its own stream: no other reader can make room for it.
    let error = codec::internal::next(&mut own, &mut reader).err().unwrap();
    assert!(
        matches!(error, codec::Error::Storage(ck_stream::Error::StorageExhausted)),
        "{error:?}"
    );
    let error = codec::internal::committed(&mut reader, record).err().unwrap();
    assert!(
        matches!(error, codec::Error::Storage(ck_stream::Error::StorageExhausted)),
        "{error:?}"
    );
    // Read for another request, the same limit is one that other readers can release.
    let mut decoder = stored.decoder_for(&other).unwrap();
    let error = codec::internal::next(&mut decoder, &mut reader).err().unwrap();
    assert!(
        matches!(error, codec::Error::Storage(ck_stream::Error::StoreFull)),
        "{error:?}"
    );
}

#[tokio::test]
async fn scattered_stored_record_under_pressure_is_retryable() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(ck_stream::Config::new(dir.path().join("pool"))).unwrap();
    let mut stored = store.create().unwrap();
    let mut other = store.create().unwrap();
    // The second record straddles two frames with another stream's frame in between.
    stored.append(b"a").unwrap();
    other.append(b"b").unwrap();
    let record = stored.append(&vec![0; ck_stream::FRAME_BYTES]).unwrap();
    stored.finish(ck_stream::Terminal::Done);
    let mut reader = store.reader(stored.id(), 1).unwrap();
    let mut decoder = stored.decoder_for(&other).unwrap();
    let mut held = Vec::new();
    let mut free = store.limits().total_metadata_bytes - store.used_metadata_bytes();
    while free > 0 {
        let mut writer = store.create().unwrap();
        let bytes = free.min(store.limits().max_metadata_bytes);
        held.push((writer.reserve_metadata(bytes).unwrap(), writer));
        free -= bytes;
    }
    let error = codec::internal::committed(&mut reader, record).err().unwrap();
    assert!(
        matches!(error, codec::Error::Storage(ck_stream::Error::StoreFull)),
        "{error:?}"
    );
    let error = codec::internal::next(&mut decoder, &mut reader).err().unwrap();
    let response = retrieval_error(error);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "1");
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
        "server_busy"
    );
    drop(held);
    assert!(matches!(
        reader.try_next(),
        std::task::Poll::Ready(Some(ck_stream::Read::Record(_)))
    ));
}

#[tokio::test]
async fn retained_gemini_calls_match_results_and_replay_their_signature() {
    use crate::flow::{Reply, StreamUpstream};

    const MODEL: &str = "gemini-2.5-flash-lite";
    let call = json!({"modelVersion":MODEL,"candidates":[{"content":{"role":"model","parts":[
        {"functionCall":{"name":"lookup","args":{}},"thoughtSignature":"dGhvdWdodA=="}
    ]},"finishReason":"STOP"}]});
    let end = json!({"modelVersion":MODEL,"candidates":[{"content":{"role":"model","parts":[{"text":"done"}]},"finishReason":"STOP"}]});
    let upstream = StreamUpstream::start([
        Reply::json(call.to_string()),
        Reply::json(call.to_string()),
        Reply::json(end.to_string()),
    ])
    .await;
    let rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [client]}}\napi-keys:\n  gemini:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}]}}\n",
        upstream.url()
    )).await;
    let mut body = json!({"model":MODEL,"input":"look it up"});
    let mut ids = Vec::new();
    for turn in 0..3 {
        let request = Request::post("/v1/responses")
            .header(AUTH.0, AUTH.1)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = crate::router(rt.clone()).oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        if turn == 2 {
            assert_eq!(answer["output"][0]["content"][0]["text"], "done");
        } else {
            let seed = answer["id"].as_str().unwrap().strip_prefix("resp_").unwrap();
            let id = format!("call_{seed}_t0");
            assert_eq!(answer["output"][1]["call_id"], id, "{answer}");
            body = json!({"model":MODEL,"previous_response_id":answer["id"],"input":[{
                "type":"function_call_output","call_id":id,"output":format!("result {turn}")
            }]});
            ids.push(id);
        }
    }
    assert_ne!(ids[0], ids[1]);
    let sent = upstream.captured();
    let last: Value = serde_json::from_slice(&sent[2].body).unwrap();
    for (i, id) in ids.into_iter().enumerate() {
        let call = &last["contents"][2 * i + 1]["parts"][0];
        assert_eq!(
            call,
            &json!({"functionCall":{"name":"lookup","args":{},"id":id},"thoughtSignature":"dGhvdWdodA=="})
        );
        assert_eq!(
            last["contents"][2 * i + 2]["parts"][0]["functionResponse"],
            json!({"name":"lookup","id":id,"response":{"result":format!("result {i}")}})
        );
    }
}
