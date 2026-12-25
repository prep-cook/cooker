//! Redirects and the request deadline.

use super::*;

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
    // cooker refuses a hop whose Host header wreq would write without Go's port
    // (DIFFERENCES "Model catalog reads"): the hops before it go out, then the
    // request fails.
    const REFUSED: &[(&str, usize)] = &[
        ("get-empty-then-default-port-location-exact", 1),
        ("get-default-port-source-exact", 0),
    ];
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
        let refused = REFUSED.iter().find(|(n, _)| case["name"] == *n).map(|(_, sent)| *sent);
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
            // A refusal names the URL invalid; reaching for port 80 fails differently.
            Err(e) if refused.is_some() => {
                assert!(String::from_utf8_lossy(&e.body).contains("invalid"), "{name}: {e:?}")
            }
            Err(_) => assert!(case["error"].as_bool().unwrap(), "{name}: unexpected error"),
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
        assert_eq!(&got, &want[..refused.unwrap_or(want.len())], "{name}");
    }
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
