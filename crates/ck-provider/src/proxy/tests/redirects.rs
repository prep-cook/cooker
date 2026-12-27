//! Redirects and the request deadline.

use super::*;

/// Recorded cases that stop here where Go goes on, with the hops sent before and the error.
/// A Host header that wreq would write without Go's port is refused, and so is a request
/// with a credential that is redirected to another origin.
const REFUSED: &[(&str, usize, &str)] = &[
    ("get-empty-then-default-port-location-exact", 1, "invalid"),
    ("get-default-port-source-exact", 0, "invalid"),
    ("get-cross-host-strips-credentials", 1, "another origin"),
    ("get-user-info-hops-exact", 2, "another origin"),
    ("get-user-info-cross-host-location-exact", 1, "another origin"),
];

/// Go's `http.Client` redirect hops for GET and POST (tests/reference/proxy/main.go),
/// replayed through [`request`] against the same scripted servers.
#[tokio::test]
async fn redirects_follow_go_http_client() {
    type Hops = Arc<Mutex<Vec<serde_json::Value>>>;
    async fn record(
        hops: Hops,
        script: Arc<serde_json::Value>,
        // Location placeholders and their values, replaced in order.
        other: Arc<[(&'static str, String); 3]>,
        request: axum::extract::Request,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let header = |name: &str| {
            parts
                .headers
                .get_all(name)
                .iter()
                .map(|v| v.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
                .join(",")
        };
        // Go's server looks the script up by `URL.Path`, unescaped.
        let raw = parts.uri.path().as_bytes();
        let mut path = Vec::with_capacity(raw.len());
        let mut i = 0;
        while i < raw.len() {
            let hex = raw
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
            match (raw[i], hex) {
                (b'%', Some(byte)) => {
                    path.push(byte);
                    i += 3;
                }
                (byte, _) => {
                    path.push(byte);
                    i += 1;
                }
            }
        }
        let path = String::from_utf8(path).unwrap();
        let target = parts.uri.path_and_query().map_or("/", |p| p.as_str()).to_owned();
        hops.lock().unwrap().push(serde_json::json!({
            "user_agent": header("user-agent"),
            "has_user_agent": parts.headers.contains_key("user-agent"),
            "accept_encoding": header("accept-encoding"),
            "method": parts.method.as_str(),
            "path": target,
            "host": header("host"),
            "referer": header("referer"),
            "authorization": header("authorization"),
            "content_type": header("content-type"),
            "content_length": header("content-length"),
            "body": String::from_utf8_lossy(&body),
        }));
        // The exact request target first, as the recorder does.
        let Some(step) = script.get(&target).or_else(|| script.get(&path)) else {
            return (http::StatusCode::OK, "done").into_response();
        };
        let status = http::StatusCode::from_u16(step["status"].as_u64().unwrap() as u16).unwrap();
        let location = other
            .iter()
            .fold(step["location"].as_str().unwrap().to_owned(), |l, (token, value)| {
                l.replace(token, value)
            });
        if location.is_empty() {
            return status.into_response();
        }
        let location = http::HeaderValue::from_bytes(location.as_bytes()).unwrap();
        (status, [(http::header::LOCATION, location)]).into_response()
    }
    let fixture = go_fixture();
    let cases = fixture["redirects"].as_array().unwrap();
    // Go's net/url builds every hop; Rust does with exact_target, and normalizes
    // otherwise, which only dot segments, escaping and malformed targets tell apart.
    // Goes to port 80, which a test cannot listen on; `go_url` tests cover its
    // Host and Referer.
    const PORT_80: &str = "get-empty-port-source-exact";
    let runs = cases.iter().filter(|case| case["name"] != PORT_80).flat_map(|case| {
        let start = case["start"].as_str().unwrap();
        let both = start == "/start";
        [(case, true)].into_iter().chain(both.then_some((case, false)))
    });
    for (case, exact) in runs {
        let name = format!("{} (exact: {exact})", case["name"].as_str().unwrap());
        let main = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (main_addr, other_port) = (main.local_addr().unwrap(), second.local_addr().unwrap().port());
        let other = Arc::new([
            ("OTHERHOST", format!("localhost:{other_port}")),
            ("MAINHOST", main_addr.to_string()),
            ("OTHER", format!("http://localhost:{other_port}")),
        ]);
        let hops: Hops = Arc::default();
        let script = Arc::new(case["script"].clone());
        for listener in [main, second] {
            let (hops, script, other) = (hops.clone(), script.clone(), other.clone());
            let app = axum::Router::new().fallback(move |request: axum::extract::Request| {
                record(hops.clone(), script.clone(), other.clone(), request)
            });
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        }
        let mut headers = GoHeaders::new();
        for (k, v) in case["headers"].as_object().unwrap() {
            headers.set(k, v.as_str().unwrap());
        }
        if exact {
            headers.exact_target();
        }
        if case["disable_compression"].as_bool().unwrap() {
            headers.disable_compression();
        }
        let base = format!("http://{main_addr}");
        let method = wreq::Method::from_bytes(case["method"].as_str().unwrap().as_bytes()).unwrap();
        let body = case["body"].as_str().map(|b| Bytes::from(b.to_owned()));
        let start = case["start"].as_str().unwrap();
        let target = match (case["target"].as_str(), case["user"].as_str()) {
            (Some(target), _) => target.replacen("MAINHOST", &main_addr.to_string(), 1),
            (None, Some(user)) => format!("http://{user}@{main_addr}{start}"),
            (None, None) => format!("{base}{start}"),
        };
        let refused = REFUSED.iter().find(|(n, ..)| case["name"] == *n);
        let result = request(
            &default_client(),
            method,
            &target,
            headers,
            body,
            Some(std::time::Duration::from_secs(10)),
        )
        .await;
        match &result {
            Ok(upstream) => {
                assert!(refused.is_none(), "{name}: not refused");
                assert_eq!(u64::from(upstream.status), case["status"].as_u64().unwrap(), "{name}");
            }
            // The refusal's own text: reaching for port 80 fails differently.
            Err(e) => match refused {
                Some((_, _, text)) => assert!(String::from_utf8_lossy(&e.body).contains(text), "{name}: {e:?}"),
                None => assert!(case["error"].as_bool().unwrap(), "{name}: unexpected error"),
            },
        }
        let got: Vec<serde_json::Value> = hops
            .lock()
            .unwrap()
            .iter()
            .map(|h| {
                let mut h = h.clone();
                let host = h["host"]
                    .as_str()
                    .unwrap()
                    .replace(&main_addr.to_string(), "BASE")
                    .replace(&format!("localhost:{other_port}"), "OTHER");
                h["host"] = host.into();
                h["referer"] = h["referer"].as_str().unwrap().replacen(&base, "BASE", 1).into();
                h
            })
            .collect();
        let want = case["hops"].as_array().unwrap();
        let sent = refused.map_or(want.len(), |(_, sent, _)| *sent);
        assert_eq!(&got, &want[..sent], "{name}");
    }
}

/// A server that redirects `/same`, `/port`, `/host` and `/scheme` to `/target` on its own or
/// another origin, and records the headers and the body of the requests that reach a target.
async fn redirecting() -> (SocketAddr, Arc<Mutex<Vec<(HeaderMap, Bytes)>>>) {
    use axum::response::IntoResponse;
    let main = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (addr, other) = (main.local_addr().unwrap(), second.local_addr().unwrap());
    let reached: Arc<Mutex<Vec<(HeaderMap, Bytes)>>> = Arc::default();
    for listener in [main, second] {
        let reached = reached.clone();
        let app = axum::Router::new().fallback(move |uri: http::Uri, headers: HeaderMap, body: Bytes| {
            let reached = reached.clone();
            async move {
                let location = match uri.path() {
                    "/same" => format!("http://{addr}/target"),
                    "/port" => format!("http://{other}/target"),
                    "/host" => format!("http://localhost:{}/target", addr.port()),
                    "/scheme" => format!("https://{addr}/target"),
                    _ => {
                        reached.lock().unwrap().push((headers, body));
                        return "done".into_response();
                    }
                };
                (
                    http::StatusCode::TEMPORARY_REDIRECT,
                    [(http::header::LOCATION, location)],
                )
                    .into_response()
            }
        });
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    }
    (addr, reached)
}

/// A request with a credential, wherever it holds it, is not redirected to another scheme,
/// host or port; within its origin the credential goes along. Nor is one with a body. One with
/// neither goes anywhere.
#[tokio::test]
async fn a_credential_never_leaves_its_origin() {
    const SECRET: &str = "sk-review-secret";
    let (addr, reached) = redirecting().await;
    let client = default_client();
    let headers = [
        "Authorization",
        "X-Api-Key",
        "X-Goog-Api-Key",
        "Api-Key",
        "Cookie",
        "X-Relay-Key",
        "X-RelayApiKey",
    ];
    let queries = [
        "?key=",
        "?page=2&api_key=",
        "?access_token=",
        "?token=",
        "?client-secret=",
    ];
    let kinds = headers
        .map(|name| (name, String::new(), String::new()))
        .into_iter()
        .chain([("", format!("u:{SECRET}@"), String::new())])
        .chain(queries.map(|query| ("", String::new(), format!("{query}{SECRET}"))));
    let send = |path: &str, exact: bool, (name, user, query): (&str, String, String), body: Option<&'static str>| {
        let mut headers = GoHeaders::new();
        headers.set("Accept", "application/json");
        headers.set("X-Session-Id", "s-1");
        if !name.is_empty() {
            headers.set(name, SECRET);
        }
        if exact {
            headers.exact_target();
        }
        let method = body.map_or(wreq::Method::GET, |_| wreq::Method::POST);
        let (client, url) = (client.clone(), format!("http://{user}{addr}{path}{query}"));
        async move { request(&client, method, &url, headers, body.map(Bytes::from), None).await }
    };
    for kind in kinds {
        for exact in [false, true] {
            let name = format!("{kind:?} (exact: {exact})");
            for path in ["/port", "/host", "/scheme"] {
                let error = send(path, exact, kind.clone(), None).await.err().expect(&name);
                let text = String::from_utf8_lossy(&error.body).into_owned();
                assert_eq!((error.status, error.scope), (502, FailureScope::Transport), "{name}");
                assert!(text.contains("another origin"), "{name}: {text}");
                assert!(!text.contains(SECRET), "{name}: {text}");
                assert!(reached.lock().unwrap().is_empty(), "{name}: {path} was followed");
            }
            let same = send("/same", exact, kind.clone(), None).await.unwrap();
            assert_eq!(same.status, 200, "{name}");
            let seen = std::mem::take(&mut *reached.lock().unwrap());
            assert_eq!(seen.len(), 1, "{name}");
            assert!(kind.0.is_empty() || seen[0].0[kind.0] == SECRET, "{name}: {seen:?}");
        }
    }
    for (path, exact) in [("/port", false), ("/port", true), ("/host", false), ("/host", true)] {
        let plain = || ("", String::new(), "?page=2&key=".to_owned());
        let error = send(path, exact, plain(), Some("{}")).await.err().expect(path);
        assert_eq!(error.status, 502, "{path} (exact: {exact})");
        assert!(reached.lock().unwrap().is_empty(), "{path} (exact: {exact})");
        let upstream = send(path, exact, plain(), None).await.unwrap();
        assert_eq!(upstream.status, 200, "{path} (exact: {exact})");
        assert_eq!(reached.lock().unwrap().drain(..).count(), 1, "{path} (exact: {exact})");
    }
    let same = ("", String::new(), String::new());
    assert_eq!(send("/same", false, same, Some("{}")).await.unwrap().status, 200);
    assert_eq!(reached.lock().unwrap()[0].1, "{}");
}

/// Go's `Client.Timeout` bounds the whole exchange: redirect hops share one deadline
/// instead of each getting the full timeout.
#[tokio::test]
async fn timeout_bounds_all_redirect_hops_together() {
    use axum::response::IntoResponse;
    const TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1000);
    const HOP: std::time::Duration = std::time::Duration::from_millis(600);
    async fn get(target: String) -> Result<RawUpstream, SendError> {
        let client = default_client();
        let route = |_: &url::Url| {
            Ok(Route {
                client: client.clone(),
                order: None,
            })
        };
        send_request_raw(
            &route,
            wreq::Method::GET,
            &target,
            GoHeaders::new(),
            None,
            Some(TIMEOUT),
        )
        .await
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|uri: http::Uri| async move {
        tokio::time::sleep(HOP).await;
        match uri.path() {
            "/1" => (http::StatusCode::FOUND, [(http::header::LOCATION, "/2")]).into_response(),
            "/2" => (http::StatusCode::FOUND, [(http::header::LOCATION, "/3")]).into_response(),
            _ => "done".into_response(),
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // One slow hop within the timeout still succeeds, body included.
    let upstream = get(format!("http://{addr}/3")).await.unwrap();
    assert_eq!(upstream.status, 200);
    let body: Vec<Bytes> = upstream.body.map(Result::unwrap).collect().await;
    assert_eq!(body.concat(), b"done");
    // Each hop is under the timeout, but the second ends past the shared deadline.
    match get(format!("http://{addr}/1")).await {
        Err(SendError::Transport { error, url }) => {
            assert!(error.is_timeout(), "{error:?}");
            assert_eq!(url, format!("http://{addr}/2"));
        }
        Err(other) => panic!("{other:?}"),
        Ok(upstream) => panic!("followed both redirects: {}", upstream.status),
    }
}

/// Once the deadline has passed, Go sends nothing: a 307 that would resend a POST
/// body to its target ends without a request, with the error a transport timeout
/// gives callers.
#[tokio::test]
async fn no_hop_is_sent_after_the_deadline() {
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    const TIMEOUT: std::time::Duration = std::time::Duration::from_millis(200);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let app = axum::Router::new().fallback(move |uri: http::Uri| {
        let seen = seen.clone();
        async move {
            if uri.path() == "/start" {
                return (
                    http::StatusCode::TEMPORARY_REDIRECT,
                    [(http::header::LOCATION, "/target")],
                )
                    .into_response();
            }
            seen.fetch_add(1, SeqCst);
            "done".into_response()
        }
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = default_client();
    // The redirect handling uses up the budget: choosing the second hop's client
    // takes longer than the whole timeout.
    let route = |next: &url::Url| {
        if next.path() == "/target" {
            std::thread::sleep(TIMEOUT);
        }
        Ok(Route {
            client: client.clone(),
            order: None,
        })
    };
    let start = format!("http://{addr}/start");
    let post = || Some(Bytes::from_static(b"{}"));
    let sent = send_request_raw(
        &route,
        wreq::Method::POST,
        &start,
        GoHeaders::new(),
        post(),
        Some(TIMEOUT),
    )
    .await;
    match sent {
        Err(SendError::Timeout { url }) => assert_eq!(url, format!("http://{addr}/target")),
        Err(other) => panic!("{other:?}"),
        Ok(upstream) => panic!("followed the redirect: {}", upstream.status),
    }
    // The same error as a transport timeout through `send_request`.
    let error = send_request(
        &route,
        wreq::Method::POST,
        &start,
        GoHeaders::new(),
        post(),
        Some(TIMEOUT),
    )
    .await
    .err()
    .unwrap();
    // `transport_error` reads nothing from the wreq error; any one will do.
    let any = default_client().get("not a url").send().await.unwrap_err();
    let transport = crate::upstream::transport_error(any);
    assert_eq!(
        (error.status, error.scope, error.body),
        (transport.status, transport.scope, transport.body)
    );
    assert_eq!(hits.load(SeqCst), 0, "the redirect target got a request");
}
