use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use ck_provider::proxy::MAX_ERROR_BODY;
use ck_server::management::api::{API_VERSION, API_VERSION_HEADER};
use futures_util::StreamExt as _;
use serde_json::Value;
use url::{Host, Url};
use wreq::{Method, RequestBuilder};

/// The management address as written; without a scheme it is `http` for `localhost` and
/// loopback addresses and `https` for any other host, because requests carry the management key.
pub(crate) fn normalize_base_url(raw: &str) -> String {
    let base = raw.trim();
    if base.is_empty() {
        return "http://127.0.0.1:8317".into();
    }
    let lower = base.to_ascii_lowercase();
    let base = if lower.starts_with("http://") || lower.starts_with("https://") {
        base.to_owned()
    } else if is_loopback(base) {
        format!("http://{base}")
    } else {
        format!("https://{base}")
    };
    base.trim_end_matches('/').to_owned()
}

fn is_loopback(address: &str) -> bool {
    match Url::parse(&format!("http://{address}"))
        .ok()
        .as_ref()
        .and_then(Url::host)
    {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        // An IPv4 loopback address written as IPv6 is one too.
        Some(Host::Ipv6(ip)) => ip.to_canonical().is_loopback(),
        None => false,
    }
}

/// The body as JSON; nothing when it cannot be read whole within the size limit.
async fn answer(response: wreq::Response) -> Option<Value> {
    let mut body = std::pin::pin!(response.bytes_stream());
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.ok()?);
        if bytes.len() > MAX_ERROR_BODY {
            return None;
        }
    }
    serde_json::from_slice(&bytes).ok()
}

/// The path that answers with the newest configuration revision.
pub(crate) const REVISIONS: &str = "/admin/v0/config/revisions?limit=1";

/// The number of the newest revision in that answer, 0 when there is none; `None` for an
/// answer of another shape.
pub(crate) fn newest_revision(head: &Value) -> Option<u64> {
    match head.get("revisions")?.as_array()?.first() {
        Some(latest) => latest.get("rev")?.as_u64(),
        None => Some(0),
    }
}

/// A request to the management server. A key replaces any userinfo of the address, and a
/// redirect is never followed, so neither the key nor the body reaches another server.
pub(crate) fn request_builder(
    http: &wreq::Client,
    method: Method,
    mut target: Url,
    secret: &str,
    if_match: Option<&str>,
    body: Option<(&str, String)>,
) -> RequestBuilder {
    if !secret.is_empty() {
        // wreq turns URL userinfo into Basic auth.
        let _ = target.set_username("");
        let _ = target.set_password(None);
    }
    let mut request = http
        .request(method, target.as_str())
        .redirect(wreq::redirect::Policy::none())
        .header(API_VERSION_HEADER, API_VERSION);
    if !secret.is_empty() {
        // Not `bearer_auth`: its string conversion refuses a non-ASCII key.
        request = request.auth(format!("Bearer {secret}").into_bytes());
    }
    if let Some(tag) = if_match {
        request = request.header("If-Match", format!("\"{tag}\""));
    }
    if let Some((content_type, body)) = body {
        request = request.header("Content-Type", content_type).body(body);
    }
    request
}

pub(crate) struct Client {
    base_url: String,
    secret: String,
    http: wreq::Client,
}

impl Client {
    pub(crate) fn new(base_url: &str, secret: &str) -> Self {
        Self {
            base_url: normalize_base_url(base_url),
            secret: secret.trim().to_owned(),
            http: ck_provider::proxy::default_client(),
        }
    }

    /// Read the revision and send one conditional write to the selected owner.
    /// `export` says that `document` is a JSON export; else it is a config file.
    /// Returns the new revision and whether the server needs a restart to apply it.
    pub(crate) async fn import_config(&self, document: String, export: bool) -> Result<(u64, bool)> {
        let head = self.request(REVISIONS, None).await?;
        let revision = newest_revision(&head).context("invalid configuration revision response")?;
        let receipt = self
            .request("/admin/v0/config/import", Some((revision, document, export)))
            .await?;
        let revision = receipt
            .get("revision")
            .and_then(Value::as_u64)
            .context("configuration import response has no revision")?;
        Ok((revision, receipt["restart_required"] == true))
    }

    /// The `detail` of an `/admin` error and the places it names. The rest of the answer and
    /// the request diagnostics are untrusted and may echo the key, so none of that is shown.
    fn refusal(&self, answer: &Value) -> String {
        let Some(error) = answer.pointer("/errors/0") else {
            return String::new();
        };
        let Some(detail) = error["detail"].as_str() else {
            return String::new();
        };
        let places: Vec<&str> = [&error["resource"], &error["pointer"]]
            .into_iter()
            .chain(error["pointers"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect();
        let mut why = format!(": {detail}");
        if !places.is_empty() {
            why = format!("{why} ({})", places.join(" "));
        }
        if !self.secret.is_empty() && why.contains(&self.secret) {
            return String::new();
        }
        // A terminal would obey escape sequences in the server's text.
        why.replace(char::is_control, " ")
    }

    async fn request(&self, path: &str, import: Option<(u64, String, bool)>) -> Result<Value> {
        let stage = if import.is_some() { "import" } else { "revisions" };
        let target =
            Url::parse(&format!("{}{path}", self.base_url)).map_err(|_| anyhow::anyhow!("invalid management URL"))?;
        let (method, revision, body) = match import {
            Some((revision, document, export)) => {
                let content = if export { "application/json" } else { "application/yaml" };
                (Method::POST, Some(revision.to_string()), Some((content, document)))
            }
            None => (Method::GET, None, None),
        };
        let request = request_builder(&self.http, method, target, &self.secret, revision.as_deref(), body);
        let exchange = async {
            let response = request
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("management {stage} request failed"))?;
            if response.status().is_redirection() {
                bail!("owner snapshot reads and atomic writes must use the final management URL without redirects");
            }
            if !response.status().is_success() {
                let status = response.status().as_u16();
                let why = match answer(response).await {
                    Some(body) if stage == "import" => self.refusal(&body),
                    _ => String::new(),
                };
                bail!("management {stage}: HTTP {status}{why}");
            }
            answer(response)
                .await
                .with_context(|| format!("invalid management {stage} response"))
        };
        tokio::time::timeout(Duration::from_secs(10), exchange)
            .await
            .map_err(|_| anyhow::anyhow!("management {stage} request timed out"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_non_ascii_management_key_is_sent() {
        let url = Url::parse("http://127.0.0.1:8317").unwrap();
        let http = ck_provider::proxy::default_client();
        let request = request_builder(&http, Method::GET, url, "密钥", None, None)
            .build()
            .unwrap();
        let sent = &request.headers()["authorization"];
        assert_eq!(sent.as_bytes(), "Bearer 密钥".as_bytes());
        assert!(sent.is_sensitive(), "the key would show in debug output");
    }

    #[test]
    fn only_loopback_gets_plain_http_without_a_scheme() {
        for local in [
            "localhost:8317",
            "LocalHost",
            "127.0.0.1:8317",
            "127.9.8.7",
            "[::1]:8317",
            "[::ffff:127.0.0.1]:8317",
        ] {
            assert_eq!(normalize_base_url(local), format!("http://{local}"));
        }
        for remote in [
            "proxy.example.com",
            "192.168.1.2:8317",
            "[2001:db8::1]:8317",
            "0.0.0.0:8317",
            "[::]:8317",
            "[::ffff:192.168.1.2]:8317",
            "localhost.example.com",
            "127.0.0.1.example.com",
            "127.0.0.1@proxy.example.com",
        ] {
            assert_eq!(normalize_base_url(remote), format!("https://{remote}"));
        }
        assert_eq!(
            normalize_base_url(" HTTP://proxy.example.com/ "),
            "HTTP://proxy.example.com"
        );
    }

    #[test]
    fn a_refusal_holds_no_control_characters() {
        let answer = serde_json::json!({"errors": [{
            "detail": "bad\u{1b}]52;c;x\u{7}", "resource": "a\rb", "pointers": ["/c\u{9b}2J"],
        }]});
        let shown = Client::new("", "fake-key").refusal(&answer);
        assert_eq!(shown, ": bad ]52;c;x  (a b /c 2J)");
    }

    /// Imports through `app`, served on this computer, and returns the error that ends it.
    async fn import_error(app: axum::Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let error = Client::new(&base, "")
            .import_config("{}".into(), true)
            .await
            .unwrap_err();
        server.abort();
        error.to_string()
    }

    fn oversized(mut body: Value) -> axum::Json<Value> {
        body["pad"] = "a".repeat(MAX_ERROR_BODY).into();
        axum::Json(body)
    }

    #[tokio::test]
    async fn an_answer_over_the_size_limit_is_refused() {
        let app = axum::Router::new().fallback(|| async { oversized(serde_json::json!({"revisions": []})) });
        assert_eq!(import_error(app).await, "invalid management revisions response");
    }

    #[tokio::test]
    async fn an_error_answer_over_the_size_limit_is_not_shown() {
        let app = axum::Router::new().fallback(|method: axum::http::Method| async move {
            if method == axum::http::Method::GET {
                return (
                    axum::http::StatusCode::OK,
                    axum::Json(serde_json::json!({"revisions": []})),
                );
            }
            let refusal = serde_json::json!({"errors": [{"detail": "refused"}]});
            (axum::http::StatusCode::BAD_REQUEST, oversized(refusal))
        });
        assert_eq!(import_error(app).await, "management import: HTTP 400");
    }
}
