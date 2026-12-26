use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use url::Url;
use wreq::{Method, RequestBuilder};

/// Go `NewClientWithBaseURL`'s base URL rules.
fn normalize_base_url(raw: &str) -> String {
    let base = raw.trim();
    if base.is_empty() {
        return "http://127.0.0.1:8317".into();
    }
    let lower = base.to_ascii_lowercase();
    let base = if lower.starts_with("http://") || lower.starts_with("https://") {
        base.to_owned()
    } else {
        format!("http://{base}")
    };
    base.trim_end_matches('/').to_owned()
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
    pub(crate) async fn import_config(&self, document: String, export: bool) -> Result<u64> {
        let head = self.request("/admin/v0/config/revisions?limit=1", None).await?;
        let revisions = head
            .get("revisions")
            .and_then(Value::as_array)
            .context("invalid configuration revision response")?;
        let revision = match revisions.first() {
            Some(latest) => latest
                .get("rev")
                .and_then(Value::as_u64)
                .context("invalid configuration revision response")?,
            None => 0,
        };
        self.request("/admin/v0/config/import", Some((revision, document, export)))
            .await?
            .get("revision")
            .and_then(Value::as_u64)
            .context("configuration import response has no revision")
    }

    fn request_builder(&self, method: Method, mut target: Url, with_auth: bool) -> RequestBuilder {
        if with_auth {
            // wreq turns URL userinfo into Basic auth. A Bearer key replaces it.
            let _ = target.set_username("");
            let _ = target.set_password(None);
        }
        let request = self
            .http
            .request(method, target.as_str())
            .redirect(wreq::redirect::Policy::none());
        if with_auth {
            // Not `bearer_auth`: its string conversion refuses a non-ASCII key.
            request.auth(format!("Bearer {}", self.secret).into_bytes())
        } else {
            request
        }
    }

    async fn request(&self, path: &str, import: Option<(u64, String, bool)>) -> Result<Value> {
        let stage = if import.is_some() { "import" } else { "revisions" };
        let initial =
            Url::parse(&format!("{}{path}", self.base_url)).map_err(|_| anyhow::anyhow!("invalid management URL"))?;
        let exchange = async {
            let with_auth = !self.secret.is_empty();
            let request = if let Some((revision, document, export)) = import {
                let content = if export { "application/json" } else { "application/yaml" };
                self.request_builder(Method::POST, initial, with_auth)
                    .header("If-Match", format!("\"{revision}\""))
                    .header("Content-Type", content)
                    .body(document)
            } else {
                self.request_builder(Method::GET, initial, with_auth)
            };
            let response = request
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("management {stage} request failed"))?;
            if response.status().is_redirection() {
                bail!("owner snapshot reads and atomic writes must use the final management URL without redirects");
            }
            if !response.status().is_success() {
                // Do not display an untrusted response body or request diagnostics: either may echo the key.
                bail!("management {stage}: HTTP {}", response.status().as_u16());
            }
            response
                .json()
                .await
                .map_err(|_| anyhow::anyhow!("invalid management {stage} response"))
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
        let client = Client::new("", "密钥");
        let url = Url::parse(&client.base_url).unwrap();
        let request = client.request_builder(Method::GET, url, true).build().unwrap();
        let sent = &request.headers()["authorization"];
        assert_eq!(sent.as_bytes(), "Bearer 密钥".as_bytes());
        assert!(sent.is_sensitive(), "the key would show in debug output");
    }
}
