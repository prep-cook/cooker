//! Replays `fixtures/quota_probe_go.json` against the Rust management router: the
//! declarative `quota_probe` of `POST /admin/v0/credentials/{id}/quota/fetch` (response
//! mapping, malformed upstream answers, token substitution, URL and header refusals) and
//! that the `reset-quota` route is gone, checking every response and every request the probe
//! sent to the local upstream.
//!
//! The fixture is a slice of the Go recording made by the removed plugin-route generator
//! at 6fecc6e: its upstream routes, credentials, plugin-free config and the steps those
//! credentials answered. No plugin handled them, so the slice needs no generator; edit the
//! fixture by hand when the contract changes. Its fetch steps hold the same quotas and
//! texts in the shape of `/admin/v0`. Replay drops the recorded `oauth.auth-dir`
//! line (`without_auth_dir`) and stages the credentials in `Config::auth_dir`.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::management::api::{self as management, Management};
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use serde_json::Value;

/// The recording's upstream: fixed answers by path, every request recorded as Go's
/// handler sees it (canonical header names, without Host and Content-Length).
#[derive(Default)]
struct Upstream {
    base: std::sync::Mutex<String>,
    seen: Arc<std::sync::Mutex<Vec<Value>>>,
}

impl Upstream {
    async fn start(&self, routes: Value) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        *self.base.lock().unwrap() = format!("http://{}", listener.local_addr().unwrap());
        let seen = self.seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(answer(stream, routes.clone(), seen.clone()));
            }
        });
    }
}

/// Records one request and answers it by its path.
async fn answer(mut stream: tokio::net::TcpStream, routes: Value, seen: Arc<std::sync::Mutex<Vec<Value>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = Vec::new();
    let head_end = loop {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap().split(' ');
    let (method, uri) = (
        request_line.next().unwrap().to_owned(),
        request_line.next().unwrap().to_owned(),
    );
    let mut header = serde_json::Map::new();
    let mut length = 0usize;
    let mut host = String::new();
    for line in lines {
        let (name, value) = line.split_once(':').unwrap();
        let name = ck_provider::proxy::canonical_header(name.trim());
        let value = value.trim().to_owned();
        if name == "Content-Length" {
            length = value.parse().unwrap();
            continue;
        }
        if name == "Host" {
            host = value;
            continue;
        }
        header
            .entry(name)
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()
            .unwrap()
            .push(value.into());
    }
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < length {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.unwrap_or(0);
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    let path = uri.split('?').next().unwrap_or_default().to_owned();
    seen.lock().unwrap().push(serde_json::json!({
        "method": method, "uri": uri, "host": host, "header": header, "body": String::from_utf8_lossy(&body),
    }));
    let response = response_for(&routes[path.as_str()]);
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// The route's recorded status, `Location` and body; 404 for a path without one.
fn response_for(route: &Value) -> String {
    let (status, text) = match route["Status"].as_u64() {
        Some(s) => (s, route["Body"].as_str().unwrap_or_default().to_owned()),
        None => (404, String::new()),
    };
    let mut response = format!(
        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
        text.len()
    );
    if let Some(location) = route["Location"].as_str().filter(|l| !l.is_empty()) {
        response.push_str(&format!("Location: {location}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&text);
    response
}

struct Dirs {
    auths: PathBuf,
    runtime_auths: std::sync::Mutex<Option<PathBuf>>,
    upstream: Upstream,
}

impl Dirs {
    fn placeholders(&self, s: &str) -> String {
        let mut s = s.replace("AUTHDIR", &self.auths.to_string_lossy());
        let upstream = self.upstream.base.lock().unwrap().clone();
        if !upstream.is_empty() {
            s = s.replace("UPSTREAM", &upstream);
        }
        s
    }

    fn normalize(&self, s: &str) -> String {
        let mut s = s.replace(&*self.auths.to_string_lossy(), "AUTHDIR");
        if let Some(auths) = self.runtime_auths.lock().unwrap().as_ref() {
            s = s.replace(&*auths.to_string_lossy(), "AUTHDIR");
        }
        let upstream = self.upstream.base.lock().unwrap().clone();
        if !upstream.is_empty() {
            s = s.replace(&upstream, "UPSTREAM");
            s = s.replace(upstream.trim_start_matches("http://"), "UPSTREAMHOST");
        }
        s
    }
}

/// The binary's app (API routes, then management) with every request coming from
/// `127.0.0.1:40000`.
async fn serve(rt: Arc<crate::Runtime>, state: Arc<Management>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = crate::app(rt, management::router(state)).layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
            req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
            next.run(req).await
        },
    ));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

async fn start(dirs: &Dirs, yaml: &str) -> String {
    let hash = bcrypt::hash("fake-secret", 4).unwrap();
    let store = Arc::new(crate::store::config_store::ConfigStore::memory_with(
        &crate::testing::without_auth_dir(&dirs.placeholders(yaml)).replace("$HASH", &hash),
    ));
    let mut config = store.load().unwrap().config;
    config.auth_dir = dirs.auths.clone();
    let credentials = ck_provider::credentials::load(&config);
    let rt = crate::testing::management_runtime(
        config,
        credentials,
        Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
    );
    *dirs.runtime_auths.lock().unwrap() = Some(rt.config().auth_dir.clone());
    serve(rt.clone(), Management::new(rt, store)).await
}

/// The recorded bodies of this route have no usable `auth_index`. The credential is part of the
/// path now, so nothing takes such a body.
async fn reset_quota(client: &wreq::Client, base: &str) -> u16 {
    let old = client.post(format!("{base}/v0/management/reset-quota"));
    let answer = old.bearer_auth("fake-secret").send().await.unwrap();
    answer.status().as_u16()
}

/// Sends one recorded request and returns the answer in the recording's shape.
async fn http_step(client: &wreq::Client, base: &str, dirs: &Dirs, args: &Value, i: usize) -> Value {
    let method = wreq::Method::from_bytes(args["method"].as_str().unwrap().as_bytes()).unwrap();
    let body = dirs.placeholders(args["body"].as_str().unwrap_or_default());
    let res = client
        .request(
            method,
            format!("{base}{}", dirs.placeholders(args["path"].as_str().unwrap())),
        )
        .header("Authorization", "Bearer fake-secret")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let content_type = res
        .headers()
        .get("content-type")
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let version = res.headers().contains_key("x-ck-version");
    let text = res.text().await.unwrap();
    // A probe URL carries the credential's token after substitution.
    assert!(!text.contains("sk-review-secret"), "step {i}: {text}");
    serde_json::json!({
        "status": status,
        "content_type": content_type,
        "body": dirs.normalize(&text),
        "version_headers": version,
    })
}

/// The recording writes some probe settings under a second spelling, which cooker does not
/// read. Go took `tier_id` when it was set, else `tierId`.
fn current_spelling(body: &str) -> String {
    [
        (r#""headers":"#, r#""header":"#),
        (r#""tier_name":"","tierName":"#, r#""tier_name":"#),
        (r#","tierId":"account.tier_id""#, ""),
        (r#""displayName":"#, r#""display_name":"#),
    ]
    .iter()
    .fold(body.to_owned(), |body, (old, new)| body.replace(old, new))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_probe_fetch_matches_go() {
    let fixture: Value = serde_json::from_str(include_str!("../../../tests/fixtures/quota_probe_go.json")).unwrap();
    let work = Path::new("/var/tmp").join(format!("quota-probe-go-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&work).unwrap();
    let dirs = Dirs {
        auths: work.join("auths"),
        runtime_auths: Default::default(),
        upstream: Upstream::default(),
    };
    std::fs::create_dir_all(&dirs.auths).unwrap();
    let client = wreq::Client::new();
    let mut base = String::new();
    let mut failures = Vec::new();
    for (i, step) in fixture["steps"].as_array().unwrap().iter().enumerate() {
        let args = &step["args"];
        let got = match step["op"].as_str().unwrap() {
            "config" => {
                base = start(&dirs, args.as_str().unwrap()).await;
                Value::Null
            }
            "auths" => {
                use std::os::unix::fs::PermissionsExt as _;
                assert!(base.is_empty(), "credentials are staged before the server starts");
                stage_obsolete_probe(&dirs);
                for (name, body) in args.as_object().unwrap() {
                    let path = dirs.auths.join(name);
                    std::fs::write(&path, dirs.placeholders(&current_spelling(body.as_str().unwrap()))).unwrap();
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                }
                Value::Null
            }
            "upstream" => {
                dirs.upstream.start(args.clone()).await;
                Value::Null
            }
            "upstream_requests" => {
                let seen = std::mem::take(&mut *dirs.upstream.seen.lock().unwrap());
                serde_json::from_str(&dirs.normalize(&Value::Array(seen).to_string())).unwrap()
            }
            "http" if args["path"] == "/v0/management/reset-quota" => {
                assert_eq!(reset_quota(&client, &base).await, 404, "step {i}");
                continue;
            }
            "http" => http_step(&client, &base, &dirs, args, i).await,
            other => panic!("unknown step {other}"),
        };
        if step["result"] != got {
            failures.push(format!(
                "step {i} {} {}\n  go:   {}\n  rust: {}",
                step["op"], args, step["result"], got
            ));
        }
    }
    assert_obsolete_settings_ignored(&client, &base, &dirs).await;
    let _ = std::fs::remove_dir_all(&work);
    assert!(
        failures.is_empty(),
        "{} step(s) differ from Go:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

fn stage_obsolete_probe(dirs: &Dirs) {
    let body = serde_json::json!({
        "type": "codex", "access_token": "local-test",
        "quota_probe": {
            "url": "UPSTREAM/mapped", "headers": {"X-Obsolete": "ignored"},
            "mapping": {
                "plan": "account.plan", "tierName": "account.tier", "tierId": "account.tier_id",
                "groups": [{"displayName": "usage.label", "buckets": [{"remaining_fraction": "fixed.frac"}]}]
            }
        }
    });
    std::fs::write(dirs.auths.join("obsolete.json"), dirs.placeholders(&body.to_string())).unwrap();
}

async fn assert_obsolete_settings_ignored(client: &wreq::Client, base: &str, dirs: &Dirs) {
    let args = serde_json::json!({"method":"POST", "path":"/admin/v0/credentials/obsolete.json/quota/fetch"});
    let before = dirs.upstream.seen.lock().unwrap().len();
    let response = http_step(client, base, dirs, &args, 0).await;
    assert_eq!(response["status"], 200);
    let body: Value = serde_json::from_str(response["body"].as_str().unwrap()).unwrap();
    assert_eq!(body["subscription"]["plan"], "team");
    assert_eq!(body["subscription"]["tier_name"], "");
    assert_eq!(body["subscription"]["tier_id"], "");
    assert_eq!(body["groups"][0]["display_name"], "");
    let seen = dirs.upstream.seen.lock().unwrap();
    let seen = &seen[before..];
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0]["uri"], "/mapped");
    assert!(seen[0]["header"].get("X-Obsolete").is_none());
}
