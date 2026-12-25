//! The upstream that api-call requests are sent to.

use axum::body::Bytes;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub(super) async fn serve() -> (String, tokio::task::JoinHandle<()>) {
    // Echoed Referer values keep the raw URL, so the proxied Content-Length depends
    // on its width. The Go recording used a five-digit ephemeral port; hosts whose
    // ephemeral range starts below 10000 can otherwise hand out a four-digit one.
    let listener = loop {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        if listener.local_addr().unwrap().port() >= 10_000 {
            break listener;
        }
    };
    let addr = listener.local_addr().unwrap().to_string();
    let own = addr.clone();
    let app = axum::Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap, body: Bytes| {
        let own = own.clone();
        async move { handle(&own, method, uri, headers, body) }
    });
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

fn handle(own: &str, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    match uri.path() {
        "/redirect" => return (StatusCode::FOUND, [(header::LOCATION, "/echo?from=redirect")]).into_response(),
        "/redirect307" => {
            return (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/echo?from=307")]).into_response();
        }
        "/chunked" => {
            let parts = futures_util::stream::iter([
                Ok::<_, std::io::Error>(Bytes::from_static(b"part")),
                Ok(Bytes::from_static(b"two")),
            ]);
            return (
                [(header::CONTENT_TYPE, "text/plain"), (header::TRAILER, "X-Foo")],
                axum::body::Body::from_stream(parts),
            )
                .into_response();
        }
        "/status" => {
            let mut res = (StatusCode::IM_A_TEAPOT, &b"teapot\xff"[..]).into_response();
            let h = res.headers_mut();
            h.insert(header::CONTENT_TYPE, "text/plain".parse().unwrap());
            h.append("x-multi", "a".parse().unwrap());
            h.append("x-multi", "b".parse().unwrap());
            return res;
        }
        _ => {}
    }
    let mut seen = BTreeMap::new();
    for name in [
        "Authorization",
        "X-Custom",
        "Content-Type",
        "User-Agent",
        "Content-Length",
        "Accept-Encoding",
        "Referer",
    ] {
        let values: Vec<Value> = headers
            .get_all(name)
            .iter()
            .map(|v| Value::from(String::from_utf8_lossy(v.as_bytes()).into_owned()))
            .collect();
        if !values.is_empty() {
            seen.insert(name, Value::Array(values));
        }
    }
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or_default();
    let host = if host == own { "<listener>" } else { host };
    let length: i64 = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .unwrap_or(0);
    // Go's json.Encoder: sorted keys, compact, trailing newline.
    let mut out = Map::new();
    out.insert("body".into(), String::from_utf8_lossy(&body).into_owned().into());
    out.insert("content_length".into(), length.into());
    out.insert("headers".into(), json!(seen));
    out.insert("host".into(), host.into());
    out.insert("method".into(), method.as_str().into());
    out.insert("path".into(), uri.path().into());
    out.insert("query".into(), uri.query().unwrap_or_default().into());
    let text = format!("{}\n", Value::Object(out));
    ([(header::CONTENT_TYPE, "application/json")], text).into_response()
}
