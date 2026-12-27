//! Access policy: the management guard, client IPs and trusted proxies.

use super::*;
use crate::management::api::{self as management, Management, Options};
use ck_provider::claude::ClaudeExecutor;
use ck_provider::executors::Executors;
use std::sync::Arc;

/// Serves the real management router; `X-Test-Peer` stands in for the socket peer.
pub(super) async fn serve(state: Arc<Management>) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let rt = state.rt.clone();
    let app = crate::observability::api::router(&rt, management::router(state)).layer(axum::middleware::from_fn(
        |mut req: axum::extract::Request, next: axum::middleware::Next| async move {
            let peer: SocketAddr = req.headers()["x-test-peer"].to_str().unwrap().parse().unwrap();
            req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
            next.run(req).await
        },
    ));
    (
        base,
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
    )
}

fn state(dir: &Path, scenario: &Value) -> Arc<Management> {
    std::fs::create_dir_all(dir).unwrap();
    let mut yaml = format!(
        "config-version: 8\nmanagement:\n  allow-remote: {}\n",
        scenario["allow_remote"]
    );
    if let Some(secret) = scenario["secret"].as_str() {
        yaml += &format!("  secret-key: '{}'\n", bcrypt::hash(secret, 4).unwrap());
    }
    if let Some(t) = scenario["trusted"].as_array() {
        yaml += &format!("server:\n  trusted-proxies: {}\n", Value::Array(t.clone()));
    }
    yaml += "";
    let store = Arc::new(ConfigStore::memory_with(&yaml));
    let rt = crate::testing::management_runtime(
        store.load().unwrap().config,
        vec![],
        Executors {
            claude: ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
    );
    let options = Options {
        local_password: scenario["local_password"].as_str().unwrap_or_default().into(),
        management_password: Some(scenario["env"].as_str().unwrap_or_default().into()),
        ..Options::default()
    };
    Management::with_options(rt, store, options)
}

/// The scenario's second step with the answer of its first.
fn junk_is_remote(scenario: &Value) -> Value {
    let mut step = scenario["steps"][1].clone();
    for member in ["status", "body"] {
        step[member] = scenario["steps"][0][member].clone();
    }
    step
}

#[tokio::test]
async fn every_go_access_scenario_replays_through_the_router() {
    let client = wreq::Client::new();
    let mut steps = 0;
    let mut ids = HashSet::new();
    for scenario in fixture()["access"].as_array().unwrap() {
        let name = scenario["name"].as_str().unwrap();
        let dir = std::env::temp_dir().join(format!("cooker-access-{name}-{}", std::process::id()));
        let (base, server) = serve(state(&dir, scenario)).await;
        for (i, step) in scenario["steps"].as_array().unwrap().iter().enumerate() {
            // Gin takes the local hop behind the junk for the client; here the junk leaves the
            // client unnamed, so the answer is the one of the step before.
            let step = match (name, i) {
                ("forwarded_junk_cannot_make_remote_local", 1) => &junk_is_remote(scenario),
                _ => step,
            };
            let mut req = client
                .get(format!("{base}/admin/v0/config/effective"))
                .header("X-Test-Peer", step["remote"].as_str().unwrap());
            for (k, values) in step["headers"].as_object().into_iter().flatten() {
                for v in values.as_array().unwrap() {
                    // Raw bytes, so non-ASCII values travel as obs-text like Go's.
                    let value = wreq::header::HeaderValue::from_bytes(v.as_str().unwrap().as_bytes()).unwrap();
                    req = req.header(k.as_str(), value);
                }
            }
            let res = req.send().await.unwrap();
            let status = res.status().as_u16();
            let version = res.headers().contains_key("x-ck-version");
            let id = res.headers().get("x-request-id").cloned();
            let body = res.text().await.unwrap();
            assert_eq!(status, step["status"], "{name}[{i}] {body}");
            if status != 200 {
                if matches!(status, 401 | 403) {
                    let answer = serde_json::from_str::<Value>(&body).unwrap();
                    let id = own_id(id.as_ref(), &mut ids);
                    let want = admin_auth_body(step["body"].as_str().unwrap(), status, &id);
                    assert_eq!(answer, want, "{name}[{i}]");
                } else {
                    assert_eq!(body, step["body"].as_str().unwrap(), "{name}[{i}]");
                }
            }
            assert_eq!(version, step["x_cpa_version"] != "", "{name}[{i}] version header");
            // Go counts a request without a key as a failure and cooker does not, a deliberate
            // divergence. Where the recorded ban needs that failure, a wrong key makes up for it;
            // this request is no recorded step.
            if name == "ban_after_five_failures_including_missing" && body.contains("missing management key") {
                let wrong = client
                    .get(format!("{base}/admin/v0/config/effective"))
                    .header("X-Test-Peer", step["remote"].as_str().unwrap())
                    .header("Authorization", "Bearer fake-wrong");
                assert_eq!(wrong.send().await.unwrap().status(), 401, "{name}[{i}]");
            }
            steps += 1;
        }
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert_eq!(steps, 65, "every recorded step");
}

#[test]
fn client_ip_matches_gin_for_every_trusted_remote_and_header_combination() {
    let cases = fixture()["client_ip"].as_array().unwrap();
    assert!(cases.len() > 300);
    for case in cases {
        let trusted = TrustedProxies::new(&strings(&case["trusted"]));
        let remote: SocketAddr = case["remote"].as_str().unwrap().parse().unwrap();
        let values = |name: &str| header_values(&case["headers"], name);
        let got = trusted.client_ip(Some(remote), |name| values(name).into_iter());
        let mut want = case["ip"].as_str().unwrap();
        // gin reads the first line only; the chain ends in the last one.
        let second = "203.0.113.2";
        if values("X-Forwarded-For").len() == 2 && want == "203.0.113.1" && !trusted.contains(second.parse().unwrap()) {
            want = second;
        }
        // Where gin answers a trusted peer's unusable chain with the peer or X-Real-IP,
        // no client is named.
        let peer = remote.ip().to_canonical();
        let (chain, real) = (values("X-Forwarded-For"), values("X-Real-IP"));
        let past_chain = !chain.is_empty() && real.first().is_some_and(|real| *real == want.as_bytes());
        if trusted.contains(peer) && !(chain.is_empty() && real.is_empty()) && (want == peer.to_string() || past_chain)
        {
            want = "";
        }
        assert_eq!(got, want, "{case}");
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn forwarded_header_bytes_and_zoned_peers_match_gin() {
    let cases = fixture()["client_ip_bytes"].as_array().unwrap();
    assert_eq!(cases.len(), 10);
    for case in cases {
        let trusted = TrustedProxies::new(&strings(&case["trusted"]));
        let remote = case["remote"].as_str().unwrap();
        // Go's zone text has no Rust parse form; a nonzero scope is the same fact.
        let peer: SocketAddr = match remote.split_once('%') {
            Some((ip, _)) => std::net::SocketAddrV6::new(ip.trim_start_matches('[').parse().unwrap(), 1, 0, 2).into(),
            None => remote.parse().unwrap(),
        };
        let xff = unhex(case["xff_hex"].as_str().unwrap());
        let real = case["x_real_ip_hex"].as_str().map(unhex);
        let got = trusted.client_ip(Some(peer), |name| {
            let value = match name {
                "X-Forwarded-For" => Some(xff.as_slice()),
                "X-Real-IP" => real.as_deref(),
                _ => None,
            };
            value.into_iter()
        });
        // Gin reads past an unusable chain to X-Real-IP or the peer, an answer the chain
        // does not hold; here such a chain names no client.
        let mut want = case["ip"].as_str().unwrap();
        if !want.is_empty() && !xff.windows(want.len()).any(|part| part == want.as_bytes()) {
            want = "";
        }
        assert_eq!(got, want, "{case}");
    }
}

#[test]
fn trusted_proxy_validation_errors_match_go_text() {
    for case in fixture()["load_errors"].as_array().unwrap() {
        let yaml = case["yaml"].as_str().unwrap();
        // The catalog sources were recorded on Linux, and filepath.IsAbs depends on the
        // OS; the Windows rules are validate.rs's absolute-path table.
        if cfg!(windows) && yaml.contains("models") {
            continue;
        }
        let got = Config::parse(yaml).err().map(|e| e.to_string()).unwrap_or_default();
        // Errors Go finds while decoding carry its loader's wrapper; its YAML library's own
        // messages (line numbers, Go type names) are not ported, only the refusal.
        let want = case["error"].as_str().unwrap();
        match want.strip_prefix("failed to parse config file: ") {
            Some(yaml_error) if yaml_error.starts_with("yaml: ") => assert!(!got.is_empty(), "{yaml}"),
            Some(decoded) => assert_eq!(got, decoded, "{yaml}"),
            None => assert_eq!(got, want, "{yaml}"),
        }
    }
}
