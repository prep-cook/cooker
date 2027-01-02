//! What a write may not add, and how a key reads, through the served router.

use base64::Engine as _;

use super::*;

const IMPORT: &str = "/admin/v0/config/import";
const APPLY: &str = "/admin/v0/config/apply";
const LONG: &str = "fake-client-key-abcd1234";

/// One request with the management key, its condition and media type; the answer as JSON.
async fn send(
    server: &Served,
    method: Method,
    path: &str,
    condition: Option<(header::HeaderName, String)>,
    media: &str,
    body: String,
) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header(header::CONTENT_TYPE, media)
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
    if let Some((name, value)) = condition {
        request = request.header(name, value);
    }
    let response = server
        .app
        .clone()
        .oneshot(request.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

fn server() -> Served {
    served(KEY, "http://127.0.0.1:1/latest", true)
}

fn global(server: &Served) -> Option<(header::HeaderName, String)> {
    let (rev, _) = server.state.config.snapshot();
    Some((header::IF_MATCH, format!("\"{rev}\"")))
}

/// Writes one resource whatever it holds now.
async fn put(server: &Served, kind: &str, id: &str, spec: Value) -> (u16, Value) {
    let (_, resources) = server.state.config.snapshot();
    let rev = resources
        .iter()
        .find(|r| r.kind.name() == kind && r.id == id)
        .map(|r| r.rev);
    let condition = match rev {
        Some(rev) => (header::IF_MATCH, format!("\"{rev}\"")),
        None => (header::IF_NONE_MATCH, "*".to_owned()),
    };
    let path = format!("/admin/v0/config/resources/{kind}/{id}");
    let body = json!({"spec": spec}).to_string();
    send(server, Method::PUT, &path, Some(condition), "application/json", body).await
}

async fn import(server: &Served, media: &str, body: String) -> (u16, Value) {
    send(server, Method::POST, IMPORT, global(server), media, body).await
}

async fn get(server: &Served, path: &str) -> Value {
    let (status, body) = send(server, Method::GET, path, None, "application/json", String::new()).await;
    assert_eq!(status, 200, "{body}");
    body
}

/// The refusal names `code` and `pointer`, and nothing of `absent`.
fn assert_refused(answer: (u16, Value), status: u16, code: &str, pointer: &str, absent: &str) {
    let (got, body) = answer;
    assert_eq!(got, status, "{pointer}: {body}");
    assert_eq!(body["errors"][0]["code"], code, "{body}");
    assert_eq!(body["errors"][0]["pointer"], pointer, "{body}");
    assert!(absent.is_empty() || !body.to_string().contains(absent), "{body}");
}

fn provider(proxy: &str, key_proxy: &str) -> Value {
    json!({"type": "claude", "base-url": "https://upstream.example.invalid", "proxy-url": proxy,
        "keys": [{"api-key": "fake-provider-key-wxyz", "proxy-url": key_proxy}]})
}

#[tokio::test]
async fn settings_the_server_cannot_use_are_refused_on_write() {
    let server = server();
    let relay = |port: i64| json!({"providers": {"codex": {"live-media-relay": {"udp-port-min": port}}}});
    let pool = json!({"providers": {"antigravity": {"connection-pool": {"idle-conn-timeout": "5"}}}});
    let bad = [
        ("server", json!({"port": 99999}), "/port"),
        ("server", json!({"port": -1}), "/port"),
        ("oauth", relay(70000), "/providers/codex/live-media-relay/udp-port-min"),
        (
            "oauth",
            pool,
            "/providers/antigravity/connection-pool/idle-conn-timeout",
        ),
        ("routing", json!({"strategy": "wrr"}), "/strategy"),
        (
            "routing",
            json!({"session-affinity-ttl": "soon"}),
            "/session-affinity-ttl",
        ),
        (
            "routing",
            json!({"session-affinity-ttl": 3600}),
            "/session-affinity-ttl",
        ),
        (
            "routing",
            json!({"cooldown": {"max-trusted-cooldown": "1 hour"}}),
            "/cooldown/max-trusted-cooldown",
        ),
        (
            "upstream",
            json!({"codex": {"stream-bootstrap-timeout": "-1s"}}),
            "/codex/stream-bootstrap-timeout",
        ),
        (
            "upstream",
            json!({"codex": {"stream-bootstrap-timeout": "never"}}),
            "/codex/stream-bootstrap-timeout",
        ),
    ];
    for (id, spec, pointer) in bad {
        assert_refused(
            put(&server, "setting", id, spec).await,
            400,
            "invalid_value",
            pointer,
            "",
        );
    }
}

#[tokio::test]
async fn an_invalid_upstream_timeout_names_its_field() {
    let server = server();
    let answer = put(
        &server,
        "setting",
        "requests",
        json!({"upstream-timeouts": {"total-seconds": 0}}),
    )
    .await;
    assert_refused(answer, 422, "invalid_config", "/upstream-timeouts/total-seconds", "");
}

#[tokio::test]
async fn proxy_addresses_the_server_cannot_use_are_refused_on_write() {
    let server = server();
    for address in [
        "not a url",
        "ftp://proxy.example.invalid",
        "proxy.example.invalid:8080",
        "http://proxy.example.invalid:99999",
        "http:proxy.example.invalid",
        "http:///proxy.example.invalid",
        "socks5://proxy.example.invalid:",
    ] {
        let answer = put(&server, "setting", "requests", json!({ "proxy-url": address })).await;
        assert_refused(answer, 400, "invalid_value", "/proxy-url", "");
    }
    for (spec, pointer) in [
        (provider("bad proxy", "direct"), "/proxy-url"),
        (provider("", "bad proxy"), "/keys/0/proxy-url"),
    ] {
        let answer = put(&server, "provider", "main", spec).await;
        assert_refused(answer, 400, "invalid_value", pointer, "");
    }
}

#[tokio::test]
async fn settings_the_server_can_use_are_stored() {
    let server = server();
    let good = [
        ("requests", json!({"proxy-url": "direct"})),
        ("requests", json!({"proxy-url": ""})),
        ("requests", json!({"proxy-url": "socks5h://user:pass@127.0.0.1:1080"})),
        ("server", json!({"port": 0})),
        ("server", json!({"port": 65535})),
        (
            "routing",
            json!({"session-affinity-ttl": "90m", "cooldown": {"max-trusted-cooldown": 30}}),
        ),
        ("upstream", json!({"codex": {"stream-bootstrap-timeout": "off"}})),
    ];
    for (id, spec) in good {
        let (status, body) = put(&server, "setting", id, spec).await;
        assert_eq!(status, 200, "{id}: {body}");
    }
}

#[tokio::test]
async fn a_client_key_is_refused_when_taken_or_unreadable() {
    let server = server();
    assert_eq!(put(&server, "client-key", "one", json!({"key": LONG})).await.0, 200);
    let again = put(&server, "client-key", "two", json!({"key": LONG})).await;
    assert_refused(again, 409, "duplicate_key", "/key", LONG);
    for key in ["x y", "fake-key ", "fake\tkey", "fake\u{a0}key", "fake\u{7}key"] {
        let answer = put(&server, "client-key", "two", json!({ "key": key })).await;
        assert_refused(answer, 400, "invalid_value", "/key", "fake");
    }
    for key in ["your-api-key-1", "your-api-key-2", " your-api-key-3"] {
        let answer = put(&server, "client-key", "two", json!({ "key": key })).await;
        assert_refused(answer, 400, "invalid_value", "/key", "your-api-key");
    }
    for (member, value, pointer) in [
        ("disabled", json!("maybe"), "/disabled"),
        ("expires-at", json!("tomorrow"), "/expires-at"),
        ("expires-at", json!("2026-12-31"), "/expires-at"),
        ("limit", json!({"tokens": 1, "usd": 1, "reset": "day"}), "/limit/usd"),
        ("limit", json!({"reset": "day"}), "/limit/tokens"),
        ("limit", json!({"usd": 0.0000001, "reset": "day"}), "/limit/usd"),
        ("limit", json!({"tokens": 0, "reset": "day"}), "/limit/tokens"),
        ("limit", json!({"tokens": -1, "reset": "day"}), "/limit/tokens"),
        ("limit", json!({"tokens": 5, "reset": "year"}), "/limit/reset"),
        ("limit", json!({"tokens": 5}), "/limit/reset"),
        ("limit", json!({"tokens": 5, "reset": "day", "left": 1}), "/limit/left"),
        ("left", json!(1), "/left"),
    ] {
        let mut spec = json!({"key": "fake-limited-key"});
        spec[member] = value;
        let answer = put(&server, "client-key", "two", spec).await;
        assert_refused(answer, 422, "invalid_config", pointer, "fake-limited-key");
    }
}

#[tokio::test]
async fn apply_commits_nothing_when_one_operation_adds_a_bad_value() {
    let server = server();
    let before = server.state.config.snapshot().0;
    let apply = |second: Value| {
        let first = json!({"op": "put", "kind": "client-key", "id": "one", "spec": {"key": LONG}});
        json!({"ops": [first, second]}).to_string()
    };
    let proxy = json!({"op": "put", "kind": "setting", "id": "requests", "spec": {"proxy-url": "no"}});
    let twice = json!({"op": "put", "kind": "client-key", "id": "two", "spec": {"key": LONG}});
    let answer = send(
        &server,
        Method::POST,
        APPLY,
        global(&server),
        "application/json",
        apply(proxy),
    )
    .await;
    assert_refused(answer, 400, "invalid_value", "/proxy-url", "");
    let answer = send(
        &server,
        Method::POST,
        APPLY,
        global(&server),
        "application/json",
        apply(twice),
    )
    .await;
    assert_refused(answer, 409, "duplicate_key", "/key", LONG);
    assert_eq!(server.state.config.snapshot().0, before);
}

#[tokio::test]
async fn an_import_is_refused_like_a_write() {
    let server = server();
    let twice = "access:\n  api-keys:\n    - fake-shared-key\n    - {key: fake-shared-key, disabled: true}\n";
    let files = [
        (
            "requests:\n  proxy-url: not a url\n",
            400,
            "invalid_value",
            "/proxy-url",
        ),
        ("server:\n  port: 99999\n", 400, "invalid_value", "/port"),
        ("server: {tls: {enable: true}}", 400, "invalid_value", "/tls/cert"),
        (
            "routing:\n  session-affinity-ttl: soon\n",
            400,
            "invalid_value",
            "/session-affinity-ttl",
        ),
        ("routing:\n  strategy: wrr\n", 400, "invalid_value", "/strategy"),
        (
            "upstream:\n  codex:\n    stream-bootstrap-timeout: never\n",
            400,
            "invalid_value",
            "/codex/stream-bootstrap-timeout",
        ),
        ("access:\n  api-keys: ['x y']\n", 400, "invalid_value", "/key"),
        ("access:\n  api-keys: [your-api-key-1]\n", 400, "invalid_value", "/key"),
        (
            "access:\n  api-keys: [fake-shared-key, fake-shared-key]\n",
            409,
            "duplicate_key",
            "/key",
        ),
        (twice, 409, "duplicate_key", "/key"),
    ];
    for (file, status, code, pointer) in files {
        let answer = import(&server, "application/yaml", file.to_owned()).await;
        assert_refused(answer, status, code, pointer, "fake-shared-key");
    }
    let export = json!({"format": "cooker-config", "version": 1, "revision": 1, "resources": [
        {"kind": "setting", "id": "requests", "spec": {"proxy-url": "not a url"}}]});
    let answer = import(&server, "application/json", export.to_string()).await;
    assert_refused(answer, 400, "invalid_value", "/proxy-url", "");
    let export = json!({"format": "cooker-config", "version": 1, "revision": 1, "resources": [
        {"kind": "setting", "id": "routing", "spec": {"strategy": "wrr"}}]});
    let answer = import(&server, "application/json", export.to_string()).await;
    assert_refused(answer, 400, "invalid_value", "/strategy", "");
}

#[tokio::test]
async fn key_resources_answer_a_masked_key() {
    let server = server();
    for (id, key) in [("long", LONG), ("twelve", "abcdefgh1234"), ("short", "abcdefg1234")] {
        assert_eq!(put(&server, "client-key", id, json!({ "key": key })).await.0, 200);
    }
    assert_eq!(put(&server, "provider", "main", provider("", "")).await.0, 200);
    for (id, masked) in [
        ("long", "\u{2026}1234"),
        ("twelve", "\u{2026}1234"),
        ("short", "\u{2026}"),
    ] {
        let shown = get(&server, &format!("/admin/v0/config/resources/client-key/{id}")).await;
        assert_eq!(shown["masked_key"], masked, "{shown}");
        assert_eq!(shown["spec"]["key"], "$secret");
    }
    let listed = get(&server, "/admin/v0/config/resources/client-key").await;
    assert!(!listed.to_string().contains(LONG), "{listed}");
    assert_eq!(listed["resources"][0]["masked_key"], "\u{2026}1234");

    let mut padded = provider("", "");
    padded["keys"][0]["api-key"] = json!("        abcd");
    assert_eq!(put(&server, "provider", "padded", padded).await.0, 200);
    let shown = get(&server, "/admin/v0/config/resources/provider/padded").await;
    assert_eq!(shown["keys"][0]["masked_key"], "\u{2026}", "{shown}");

    let shown = get(&server, "/admin/v0/config/resources/provider/main").await;
    assert_eq!(shown["keys"][0]["masked_key"], "\u{2026}wxyz", "{shown}");
    assert_eq!(shown["keys"][0]["id"], shown["spec"]["keys"][0]["@id"]);
    assert!(!shown.to_string().contains("fake-provider-key"), "{shown}");

    let revealed = get(
        &server,
        "/admin/v0/config/resources/client-key/long?include_secrets=true",
    )
    .await;
    assert_eq!(
        (&revealed["spec"]["key"], &revealed["masked_key"]),
        (&json!(LONG), &json!("\u{2026}1234"))
    );
}

#[tokio::test]
async fn a_credential_document_with_an_unusable_proxy_is_refused() {
    let server = server();
    for proxy in [json!("not a url"), json!(123), json!("http://user:%24secret@localhost")] {
        let text = json!({"type": "claude", "access_token": "fixture", "proxy_url": proxy}).to_string();
        let data = base64::engine::general_purpose::STANDARD.encode(text);
        let body = json!({"documents": [{"name": "claude-proxy.json", "data": data, "if_none_match": true}]});
        let path = "/admin/v0/credential-sources/batch";
        let answer = send(&server, Method::POST, path, None, "application/json", body.to_string()).await;
        assert_refused(answer, 400, "invalid_value", "/documents/0/proxy_url", "not a url");
    }
}

/// An address that passes the write check but that no client can be built for: the
/// management probe must not leave directly instead, from its own request or the config.
#[tokio::test]
async fn the_probe_does_not_bypass_a_proxy_that_cannot_be_built() {
    let server = server();
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", upstream.local_addr().unwrap());
    let unbuildable = format!("http://user:{}@127.0.0.1:9", "p".repeat(70000));
    let probe = |proxy: &str| json!({"method": "GET", "url": url, "proxy_url": proxy}).to_string();
    let call = |body| {
        send(
            &server,
            Method::POST,
            "/admin/v0/probes",
            None,
            "application/json",
            body,
        )
    };
    let own = tokio::select! {
        answer = call(probe(&unbuildable)) => answer,
        _ = upstream.accept() => panic!("the request's proxy was bypassed"),
    };
    assert_eq!(own.0, 502, "{}", own.1);
    assert_eq!(
        put(&server, "setting", "requests", json!({ "proxy-url": unbuildable }))
            .await
            .0,
        200
    );
    let stored = tokio::select! {
        answer = call(probe("")) => answer,
        _ = upstream.accept() => panic!("the configured proxy was bypassed"),
    };
    assert_eq!(stored.0, 502, "{}", stored.1);
}

#[tokio::test]
async fn a_probe_does_not_borrow_a_proxy_from_another_entry_with_the_same_key() {
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", upstream.local_addr().unwrap());
    let config = format!(
        "config-version: 8\nrequests: {{proxy-url: 'http://user:{}@127.0.0.1:9'}}\n\
         api-keys:\n  claude:\n  - base-url: https://upstream.example.invalid\n    keys: [{{api-key: fake-duplicate, proxy-url: direct}}]\n  - base-url: https://upstream.example.invalid\n    keys: [{{api-key: fake-duplicate, prefix: second}}]\n",
        "p".repeat(70000)
    );
    let mut auth_index = String::new();
    let options = Options {
        management_password: Some(KEY.into()),
        update_check_disabled: Some(true),
        ..Default::default()
    };
    let server = served_with(&config, options, |rt| {
        let mut credentials: Vec<_> = rt.store().snapshot().iter().map(|c| (**c).clone()).collect();
        assert_eq!(credentials.len(), 2);
        let credential = credentials
            .iter_mut()
            .find(|c| c.attributes.get("prefix").is_some_and(|p| p == "second"))
            .unwrap();
        // Identical keys and base URLs share an index unless the credential names one.
        credential.attributes.insert("auth_index_seed".into(), "second".into());
        auth_index = ck_provider::credentials::auth_index(credential);
        rt.store().reconcile(credentials);
    });
    let body =
        json!({"method": "GET", "url": url, "auth_index": auth_index, "header": {"Authorization":"Bearer $TOKEN$"}})
            .to_string();
    let answer = tokio::select! {
        answer = send(&server, Method::POST, "/admin/v0/probes", None, "application/json", body) => answer,
        _ = upstream.accept() => panic!("the probe bypassed the global proxy"),
    };
    assert_eq!(answer.0, 502, "{}", answer.1);
}

#[tokio::test]
async fn proxy_passwords_on_resource_reads_writes_and_imports() {
    let server = server();
    let url = "http://team%40work:fake%3Apw@localhost:9011";
    let mask = "http://team%40work:$secret@localhost:9011";
    let other = "http://team%40work:$secret@localhost:9012";
    let path = "/admin/v0/config/resources/provider/main";
    let (status, receipt) = put(&server, "provider", "main", provider(url, url)).await;
    assert_eq!(status, 200, "{receipt}");
    assert!(!receipt["changes"].to_string().contains("team%40work"));
    assert_eq!(receipt["resource"]["spec"]["proxy-url"], mask);
    let mut shown = get(&server, path).await["spec"].clone();
    assert_eq!(shown["proxy-url"], mask);
    assert_eq!(shown["keys"][0]["proxy-url"], mask);
    assert_eq!(put(&server, "provider", "main", shown.clone()).await.0, 200);
    let effective = get(&server, "/admin/v0/config/effective").await;
    assert_eq!(effective["api-keys"]["claude"][0]["keys"][0]["proxy-url"], mask);
    let mut export = get(&server, "/admin/v0/config/export").await;
    assert!(!export.to_string().contains("team%40work"));
    let index = export["resources"]
        .as_array()
        .unwrap()
        .iter()
        .position(|r| r["id"] == "main")
        .unwrap();
    assert_eq!(export["resources"][index]["spec"]["proxy-url"], "$secret");
    export["resources"][index]["spec"]["keys"][0]["proxy-url"] = other.into();
    let answer = import(&server, "application/json", export.to_string()).await;
    assert_refused(answer, 400, "invalid_value", "/keys/0/proxy-url", "fake%3Apw");
    export["resources"][index]["spec"] = shown.clone();
    let (status, answer) = import(&server, "application/json", export.to_string()).await;
    assert_eq!(status, 200, "{answer}");
    for pointer in ["/proxy-url", "/keys/0/proxy-url"] {
        *shown.pointer_mut(pointer).unwrap() = other.into();
        let answer = put(&server, "provider", "main", shown.clone()).await;
        assert!(
            answer.1["errors"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("password again")
        );
        assert_refused(answer, 400, "invalid_value", pointer, "fake%3Apw");
        *shown.pointer_mut(pointer).unwrap() = mask.into();
    }
    let saved = get(&server, &format!("{path}?include_secrets=true")).await;
    assert_eq!(saved["spec"]["proxy-url"], url);
    assert_eq!(saved["spec"]["keys"][0]["proxy-url"], url);
    assert!(!saved["spec"].to_string().contains("$secret"));
}

#[tokio::test]
async fn server_proxy_password_on_patch_and_dry_run() {
    let server = server();
    let path = "/admin/v0/config/resources/setting/requests";
    let url = "socks5://team:fake-pw@localhost:9011";
    let mask = "socks5://team:$secret@localhost:9011";
    let spec = |url: &str| json!({"proxy-url":url});
    let missing = put(&server, "setting", "requests", spec(mask)).await;
    assert_refused(missing, 400, "invalid_value", "/proxy-url", "team");
    assert_eq!(put(&server, "setting", "requests", spec(url)).await.0, 200);
    let effective = get(&server, "/admin/v0/config/effective").await;
    assert_eq!(effective["requests"]["proxy-url"], mask);
    let shown = get(&server, path).await;
    assert_eq!(shown["spec"], spec(mask));
    let patch = |target, body: Value| {
        send(
            &server,
            Method::PATCH,
            target,
            Some((header::IF_MATCH, format!("\"{}\"", shown["rev"]))),
            "application/json",
            body.to_string(),
        )
    };
    assert_eq!(patch(path, shown["spec"].clone()).await.0, 200);
    let dry = format!("{path}?dry_run=true");
    let refused = patch(&dry, spec("socks5h://team:$secret@localhost:9011")).await;
    assert_refused(refused, 400, "invalid_value", "/proxy-url", "fake-pw");
    let revealed = format!("{path}?include_secrets=true");
    assert_eq!(get(&server, &revealed).await["spec"], spec(url));
    assert_eq!(patch(path, json!({"proxy-url":null})).await.0, 200);
    assert_eq!(get(&server, &revealed).await["spec"], json!({}));
}
