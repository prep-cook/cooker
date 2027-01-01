use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes, to_bytes};
use axum::extract::OriginalUri;
use axum::http::{HeaderMap, Request, StatusCode, header};
use ck_config::Config;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::{Runtime, store::credential_store::CredentialDb};

const COMPACT: &str = "/v1/responses/compact";
const RESPONSES: &str = "/v1/responses";
const BACKEND: &str = "/backend-api/codex";
const MODEL: &str = "gpt-5.5";

type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

struct Server {
    rt: Arc<Runtime>,
    seen: Seen,
    upstream: tokio::task::JoinHandle<std::io::Result<()>>,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn new(api_key: bool, content_type: &'static str, reply: String) -> Self {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let logged = seen.clone();
        let upstream =
            axum::Router::new().fallback(move |OriginalUri(uri): OriginalUri, headers: HeaderMap, body: Bytes| {
                let (logged, reply) = (logged.clone(), reply.clone());
                async move {
                    logged
                        .lock()
                        .unwrap()
                        .push((uri.path().to_owned(), headers, parse(&body)));
                    ([(header::CONTENT_TYPE, content_type)], reply)
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{BACKEND}", listener.local_addr().unwrap());
        let upstream = tokio::spawn(axum::serve(listener, upstream).into_future());
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::testing::config_store(&dir.path().join("cooker.db")).unwrap());
        let db = CredentialDb::initialize(store).unwrap();
        let mut config = String::from(
            "access: {api-keys: [{key: client, limit: {tokens: 51, reset: never}}]}\n\
             observability: {usage: {usage-statistics-enabled: true}}\n",
        );
        if api_key {
            config += &format!(
                "api-keys:\n  codex:\n    - base-url: {url}\n      keys: [{{api-key: fake-key}}]\n      models: [{{name: {MODEL}}}]\n"
            );
        }
        let mut config = Config::parse(&config).unwrap();
        config.auth_dir = db.auth_dir();
        let credentials = if api_key {
            ck_provider::credentials::from_config(&config)
        } else {
            let meta = json!({"type":"codex", "access_token":"fake-token", "account_id":"fake-account"});
            let path = config.auth_dir.join("codex-test.json");
            db.save(&path, meta.to_string().as_bytes()).unwrap();
            let mut credentials = db.scan(&config).unwrap().credentials;
            credentials[0].attributes.insert("base_url".into(), url);
            credentials
        };
        let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
        let control = crate::testing::control(Arc::new(config)).await;
        let rt = Runtime::new(control, streams, credentials, db).unwrap();
        rt.usage_queue().configure(true, &rt.config());
        Self {
            rt,
            seen,
            upstream,
            _dir: dir,
        }
    }

    async fn call(&self, path: &str, body: Value) -> (StatusCode, Bytes) {
        let request = Request::post(path)
            .header(header::AUTHORIZATION, "Bearer client")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let reply = crate::router(self.rt.clone()).oneshot(request).await.unwrap();
        (reply.status(), to_bytes(reply.into_body(), 1 << 20).await.unwrap())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.upstream.abort();
    }
}

fn parse(body: &[u8]) -> Value {
    serde_json::from_slice(body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(body)))
}

fn event(kind: &str, fields: Value) -> String {
    let mut data = fields;
    data["type"] = json!(kind);
    format!("event: {kind}\ndata: {data}\n\n")
}

fn capsule() -> Value {
    json!({"type":"compaction", "id":"cmp_fake", "encrypted_content":"opaque-test-value"})
}

fn usage() -> Value {
    json!({"input_tokens":14, "output_tokens":3, "total_tokens":17,
           "input_tokens_details":{"cached_tokens":2}, "output_tokens_details":{"reasoning_tokens":1}})
}

fn response(status: &str, output: Value) -> Value {
    json!({"id":"resp_mock", "object":"response", "model":MODEL, "created_at":1, "status":status, "output":output})
}

fn started() -> String {
    let fields = json!({"response":response("in_progress", json!([]))});
    event("response.created", fields.clone()) + &event("response.in_progress", fields)
}

fn compacted() -> String {
    let mut provisional = capsule();
    provisional.as_object_mut().unwrap().remove("encrypted_content");
    event(
        "response.output_item.added",
        json!({"output_index":0, "item":provisional}),
    ) + &event(
        "response.compaction.compacting",
        json!({"output_index":0, "item_id":"cmp_fake"}),
    ) + &event("response.metadata", json!({"metadata":{}}))
        + &event("response.output_item.done", json!({"output_index":0, "item":capsule()}))
}

fn completed(output: Value) -> String {
    let mut terminal = response("completed", output);
    terminal["usage"] = usage();
    event("response.completed", json!({"response":terminal}))
}

#[tokio::test]
async fn codex_compact_sign_in_uses_last_trigger_and_reports_usage() {
    let stale = json!([{"type":"compaction", "id":"stale", "encrypted_content":"not-the-done-item"}]);
    let server = Server::new(false, "text/event-stream", started() + &compacted() + &completed(stale)).await;
    let message = json!({"type":"message", "role":"user", "content":[{"type":"input_text", "text":"history"}]});
    let trigger = json!({"type":"compaction_trigger"});
    for input in [json!([message]), json!([trigger, message]), json!([message, trigger])] {
        let (status, bytes) = server
            .call(COMPACT, json!({"model":MODEL, "input":input, "store":true}))
            .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
        let body = parse(&bytes);
        assert_eq!(body["object"], "response.compaction");
        assert_eq!(body["status"], "completed");
        assert_eq!(body["output"], json!([capsule()]));
        let mut expected_usage = usage();
        expected_usage["input_tokens_details"]["cache_write_tokens"] = json!(0);
        assert_eq!(body["usage"], expected_usage);
        let seen = server.seen.lock().unwrap();
        let (path, headers, sent) = seen.last().unwrap();
        assert_eq!(path, &format!("{BACKEND}/responses"));
        assert_eq!(headers[header::ACCEPT], "text/event-stream");
        assert_eq!(headers["chatgpt-account-id"], "fake-account");
        assert_eq!(sent["stream"], true);
        assert_eq!(sent["store"], false);
        assert_eq!(sent["input"], json!([message, trigger]));
    }
    assert_eq!(server.rt.control.quota().standing("key-1").unwrap().used, 51);
    let rows = server.rt.usage_queue().pop_oldest(10);
    assert_eq!(rows.len(), 3);
    for row in rows {
        let row = parse(&row);
        assert_eq!(row["endpoint"], "POST /v1/responses/compact");
        assert_eq!(row["tokens"]["total_tokens"], 17);
    }
}

#[tokio::test]
async fn codex_compact_sign_in_requires_completion_and_item() {
    let failed = event(
        "response.failed",
        json!({"response":{"status":"failed", "error":{"status":502}, "usage":usage()}}),
    );
    let partial = completed(json!([])).trim_end_matches('\n').to_owned();
    for (name, tail, charged) in [
        ("failed after item", compacted() + &failed, 17),
        ("ended after item", compacted(), 0),
        ("partial completion", compacted() + &partial, 0),
        (
            "incomplete response",
            compacted()
                + &event(
                    "response.incomplete",
                    json!({"response":response("incomplete", json!([]))}),
                ),
            0,
        ),
        ("no item", completed(json!([])), 17),
    ] {
        let server = Server::new(false, "text/event-stream", started() + &tail).await;
        let (status, bytes) = server.call(COMPACT, json!({"model":MODEL, "input":"history"})).await;
        assert!(
            status.is_client_error() || status.is_server_error(),
            "{name}: {status} {}",
            String::from_utf8_lossy(&bytes),
        );
        assert!(parse(&bytes)["error"].is_object(), "{name}");
        assert_eq!(
            server.rt.control.quota().standing("key-1").unwrap().used,
            charged,
            "{name}"
        );
        assert_eq!(server.seen.lock().unwrap()[0].0, format!("{BACKEND}/responses"));
    }
}

#[tokio::test]
async fn codex_compact_api_key_keeps_native_endpoint() {
    let reply = json!({"object":"response.compaction", "output":[capsule()], "usage":usage()});
    let server = Server::new(true, "application/json", reply.to_string()).await;
    let (status, bytes) = server.call(COMPACT, json!({"model":MODEL, "input":"history"})).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(parse(&bytes)["output"], reply["output"]);
    let seen = server.seen.lock().unwrap();
    let (path, headers, sent) = &seen[0];
    assert_eq!(path, &format!("{BACKEND}/responses/compact"));
    assert_eq!(headers[header::ACCEPT], "application/json");
    assert!(sent.get("stream").is_none());
    assert_eq!(sent["input"].as_array().unwrap().len(), 1);
    assert_eq!(sent["input"][0]["type"], "message");
}

#[tokio::test]
async fn codex_compact_responses_preserve_items_on_stream_and_replay() {
    let server = Server::new(
        false,
        "text/event-stream",
        started() + &compacted() + &completed(json!([])),
    )
    .await;
    let trigger = json!({"type":"compaction_trigger"});
    let request = json!({"model":MODEL, "input":[trigger], "stream":true});
    let (status, bytes) = server.call(RESPONSES, request).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    let text = std::str::from_utf8(&bytes).unwrap();
    let frame = |kind| {
        text.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| parse(data.as_bytes()))
            .find(|data| data["type"] == kind)
            .unwrap_or_else(|| panic!("missing {kind}: {text}"))
    };
    let added = frame("response.output_item.added");
    assert_eq!(added["item"], json!({"type":"compaction", "id":"cmp_fake"}));
    let returned = &frame("response.output_item.done")["item"];
    assert_eq!(*returned, capsule());
    assert_eq!(frame("response.completed")["response"]["output"], json!([returned]));
    let (status, bytes) = server
        .call(RESPONSES, json!({"model":MODEL, "input":[returned, trigger]}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(parse(&bytes)["output"], json!([capsule()]));
    assert_eq!(server.seen.lock().unwrap()[1].2["input"], json!([capsule(), trigger]));
}
