//! Quota and probes: their contract cases, and how a credential is named in a path. Loopback
//! only.

use std::path::Path;

use ck_provider::credential::Credential;
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use super::super::*;
use super::Case;

const TOKEN: &str = "v0-test-access-token";
/// What the local server answers: a quota in the normalized shape.
const QUOTA: &str = concat!(
    r#"{"subscription":{"plan":"pro"},"#,
    r#""groups":[{"display_name":"G","buckets":[{"window":"5h","remaining_fraction":0.5}]}],"#,
    r#""summary":[{"key":"k","label":"Spend","value":1}]}"#
);

/// A local server, also as an HTTP proxy: `answer` turns a request into the body of its
/// answer. It sends no `Date`, so the answers in `api/examples.json` do not change from
/// run to run.
async fn upstream(answer: fn(&str) -> String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                // Every request here is one small packet without a body.
                let mut packet = [0; 4096];
                let read = stream.read(&mut packet).await.unwrap_or_default();
                let request = String::from_utf8_lossy(&packet[..read]);
                let (body, sent) = (answer(&request), authorization(&request));
                let length = body.len();
                let mut head = format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close");
                if !sent.is_empty() {
                    head = format!("{head}\r\nX-Echo: {sent}");
                }
                let _ = stream.write_all(format!("{head}\r\n\r\n{body}").as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    url
}

/// The `Authorization` header of a request as sent.
fn authorization(request: &str) -> &str {
    let lines = request.lines().filter_map(|line| line.split_once(": "));
    let mut found = lines.filter(|(name, _)| name.eq_ignore_ascii_case("authorization"));
    found.next().map(|(_, value)| value).unwrap_or_default()
}

fn credential(name: &str, probe_url: Option<&str>) -> Credential {
    let mut metadata = json!({"type": "claude", "access_token": TOKEN});
    if let Some(url) = probe_url {
        metadata["quota_probe"] = json!({"url": url, "header": {"Authorization": "Bearer $TOKEN$"}});
    }
    let dir = Path::new("/auths");
    let metadata = metadata.as_object().unwrap().clone();
    ck_provider::credentials::from_document(dir, &dir.join(name), metadata)
        .unwrap()
        .unwrap()
}

/// The served router with a credential for each outcome of a quota fetch, and the local
/// server as the global proxy.
fn quota_server() -> BoxFuture<'static, Served> {
    async {
        let probed = "http://upstream.invalid/usage";
        let credentials = vec![
            credential("probe.json", Some(probed)),
            credential("team/a b.json", None),
            credential("plain.json", None),
            credential("failing.json", Some("ftp://upstream.invalid/usage")),
        ];
        served(upstream(|_| QUOTA.to_owned()).await, credentials)
    }
    .boxed()
}

/// The served router over `credentials`, with `up` as the global proxy.
fn served(up: String, credentials: Vec<Credential>) -> Served {
    let yaml = format!("config-version: 8\nrequests:\n  proxy-url: {up}\n");
    let store = Arc::new(ConfigStore::memory_with(&yaml));
    let executors = Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    let rt = crate::testing::management_runtime(store.load().unwrap().config, credentials, executors);
    let options = Options {
        management_password: Some(KEY.to_owned()),
        ..Options::default()
    };
    let state = Management::with_options(rt.clone(), store, options);
    let app = crate::app(rt.clone(), management::router(state.clone()));
    Served {
        app: crate::observability::api::router(&rt, app),
        state,
        headers: Vec::new(),
        blocked: None,
        held: None,
    }
}

const fn fetch(status: u16, path: &'static str) -> Case {
    Case {
        operation: "fetchCredentialQuota",
        status,
        path,
        body: "",
        setup: quota_server,
    }
}

const fn probe(status: u16, body: &'static str) -> Case {
    Case {
        operation: "createProbe",
        status,
        path: "/admin/v0/probes",
        body,
        setup: quota_server,
    }
}

pub(super) const CASES: &[Case] = &[
    fetch(200, "/admin/v0/credentials/probe.json/quota/fetch"),
    fetch(404, "/admin/v0/credentials/none.json/quota/fetch"),
    fetch(501, "/admin/v0/credentials/plain.json/quota/fetch"),
    fetch(502, "/admin/v0/credentials/failing.json/quota/fetch"),
    probe(200, r#"{"method":"GET","url":"http://upstream.invalid/usage"}"#),
    probe(
        400,
        r#"{"method":"GET","url":"http://upstream.invalid/usage","headers":{}}"#,
    ),
    probe(400, r#"{"METHOD":"GET","url":"http://upstream.invalid/usage"}"#),
    probe(
        400,
        r#"{"method":"GET","method":"GET","url":"http://upstream.invalid/usage"}"#,
    ),
    probe(400, r#"{"method":"GET","url":"http://upstream.invalid/usage"} {}"#),
    probe(400, r#"["GET","http://upstream.invalid/usage"]"#),
    probe(
        400,
        r#"{"method":"GET","url":"http://upstream.invalid/usage","header":{"x":1}}"#,
    ),
    probe(
        502,
        r#"{"method":"GET","url":"http://127.0.0.1:1/","proxy_url":"direct"}"#,
    ),
];

#[tokio::test]
async fn a_credential_id_is_one_percent_encoded_segment() {
    let server = quota_server().await;
    let path = "/admin/v0/credentials/team%2Fa%20b.json/quota/fetch";
    let (status, _, body) = server.call(Method::POST, path, Some(KEY)).await;
    // Found: it only declares no probe.
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
}

/// Fetches the quota of `probe.json` from an upstream that answers with `answer`, whose
/// quota probe also has `mapping`.
async fn fetched(answer: fn(&str) -> String, mapping: Option<Value>) -> Value {
    let mut probed = credential("probe.json", Some("http://upstream.invalid/usage"));
    if let Some(mapping) = mapping {
        probed.metadata["quota_probe"]["mapping"] = mapping;
    }
    let server = served(upstream(answer).await, vec![probed]);
    let path = "/admin/v0/credentials/probe.json/quota/fetch";
    let (status, _, body) = server.call(Method::POST, path, Some(KEY)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// The upstream echoes the header it got, so the token was substituted. What is no member
/// of a quota is dropped; the text of a quota member is passed on as sent, as before the
/// route moved.
#[tokio::test]
async fn an_echoed_token_only_comes_back_in_a_quota_text() {
    let echo = |request: &str| {
        let sent = authorization(request);
        json!({"authorization": sent, "groups": [{"display_name": "G", "buckets": [{"window": "5h", "remaining_fraction": 0.5}]}]}).to_string()
    };
    let quota = fetched(echo, None).await;
    assert!(!quota.to_string().contains(TOKEN), "{quota}");
    let echo = |request: &str| {
        let sent = authorization(request);
        json!({"groups": [{"buckets": [{"window": "5h", "remaining_fraction": 0.5, "description": sent}]}]}).to_string()
    };
    let quota = fetched(echo, None).await;
    assert_eq!(
        quota["groups"][0]["buckets"][0]["description"],
        format!("Bearer {TOKEN}"),
        "{quota}"
    );
}

/// Two finite amounts whose quotient is not: 0, never `null`.
#[tokio::test]
async fn a_fraction_past_the_number_range_is_zero() {
    let mapping = json!({"groups": [{"buckets": [
        {"window": "5h", "remaining_amount": "left", "total_amount": "total"},
    ]}]});
    let quota = fetched(|_| r#"{"left":1e308,"total":1e-308}"#.to_owned(), Some(mapping)).await;
    assert_eq!(
        quota["groups"][0]["buckets"][0]["remaining_fraction"],
        json!(0.0),
        "{quota}"
    );
}
