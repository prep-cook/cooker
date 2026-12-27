//! Management API client with authenticated requests, URL redaction and no redirects.
use ck_config::gostr::GoStr;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::management_client::{REVISIONS, newest_revision, normalize_base_url, request_builder};

mod errors;
mod owner;

/// A JSON object as Go decodes it into `map[string]any`.
pub type Object = Map<String, Value>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientKey {
    pub id: String,
    pub rev: u64,
}

/// An authorized original document and its content precondition; never debug-print it.
#[derive(Clone)]
pub struct CredentialSource {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

pub struct CredentialSources {
    pub auth_dir: std::path::PathBuf,
    pub documents: BTreeMap<String, CredentialSource>,
}

/// An id as one segment of a path, where `+` does not stand for a space.
fn segment(id: &str) -> String {
    ck_provider::gostr::query_escape(id).replace('+', "%20")
}

/// Never quotes the answer, which may repeat what was sent.
const INVALID_ANSWER: &str = "invalid response from the management server";

/// One read of the server's log.
#[derive(Debug, Default)]
pub struct LogPage {
    pub lines: Vec<String>,
    /// Names the place the next read starts from; none while there is no log.
    pub marker: Option<String>,
    /// The sent marker was stale: `lines` start over from the newest.
    pub reset: bool,
}

struct Response {
    status: u16,
    body: Vec<u8>,
    revision: Option<u64>,
}

/// A credential as the list showed it.
#[derive(Clone, Default)]
pub struct AuthFile {
    pub id: String,
    /// Hash of the document that an edit was decided on.
    pub hash: String,
}

impl AuthFile {
    pub fn of(row: &Object) -> Self {
        let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
        AuthFile {
            id: text("id"),
            hash: text("document_hash"),
        }
    }

    fn path(&self) -> String {
        format!("/admin/v0/credentials/{}", segment(&self.id))
    }
}

pub struct Client {
    base_url: String,
    secret: Mutex<String>,
    http: wreq::Client,
}

impl Client {
    pub fn new(base_url: &str, secret: &str) -> Self {
        Client {
            base_url: normalize_base_url(base_url),
            secret: Mutex::new(secret.trim().to_owned()),
            http: ck_provider::proxy::default_client(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Go `SetSecretKey`.
    pub fn set_secret_key(&self, secret: &str) {
        *self.secret.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = secret.trim().to_owned();
    }

    fn secret(&self) -> String {
        self.secret
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn request(&self, method: wreq::Method, path: &str, body: Option<String>) -> Result<(u16, Vec<u8>), String> {
        let response = self.exchange(method, path, body, None).await?;
        Ok((response.status, response.body))
    }

    /// One exchange with the operator-selected server. Never forward credentials,
    /// callback bodies, or state-bearing URLs to a redirect target.
    async fn exchange(
        &self,
        method: wreq::Method,
        path: &str,
        body: Option<String>,
        if_match: Option<&str>,
    ) -> Result<Response, String> {
        let url = format!("{}{path}", self.base_url);
        let mut op = method.as_str().go_lower();
        op[..1].make_ascii_uppercase();
        let fail = |reason: &str| {
            format!(
                "{op} {}: {reason}",
                ck_config::gostr::quote(ck_provider::redact::url(&url))
            )
        };
        let target = url::Url::parse(&url).map_err(|e| fail(&e.to_string()))?;
        let body = body.map(|body| ("application/json", body));
        let request = request_builder(&self.http, method, target, &self.secret(), if_match, body);
        let mut headers_seen = false;
        let exchange = async {
            let response = request.send().await.map_err(|e| fail(&cause(&e)))?;
            headers_seen = true;
            let status = response.status().as_u16();
            if response.status().is_redirection() {
                return Err("management requests must use the final management URL without redirects".into());
            }
            let revision = response
                .headers()
                .get("ETag")
                .and_then(|tag| tag.to_str().ok())
                .and_then(|tag| tag.strip_prefix('"')?.strip_suffix('"')?.parse().ok());
            let body = response.bytes().await.map_err(|e| cause(&e))?.to_vec();
            Ok(Response { status, body, revision })
        };
        match tokio::time::timeout(Duration::from_secs(10), exchange).await {
            Ok(result) => result,
            Err(_) if headers_seen => {
                Err("context deadline exceeded (Client.Timeout or context cancellation while reading body)".into())
            }
            Err(_) => Err(fail(
                "context deadline exceeded (Client.Timeout exceeded while awaiting headers)",
            )),
        }
    }

    /// Go `get`/`put`/`patch`: a status of 400 or more is `HTTP <code>: <body>`.
    async fn checked(&self, method: wreq::Method, path: &str, body: Option<String>) -> Result<Vec<u8>, String> {
        let (code, data) = self.request(method, path, body).await?;
        if code >= 400 {
            return Err(self.http_error(code, &data));
        }
        Ok(data)
    }

    /// The global revision an apply names; the operations carry their own conditions.
    async fn revision(&self) -> Result<u64, String> {
        let head = Value::Object(self.get_json(REVISIONS).await?);
        newest_revision(&head).ok_or_else(|| "invalid configuration revision response".to_owned())
    }

    /// Atomic owner applies require a completed revision receipt.
    async fn apply(&self, body: String) -> Result<(), String> {
        let revision = self.revision().await?;
        let response = self
            .exchange(
                wreq::Method::POST,
                "/admin/v0/config/apply",
                Some(body),
                Some(&revision.to_string()),
            )
            .await?;
        self.check_owner_commit(response.status, &response.body)
    }

    /// Go `getJSON`.
    pub async fn get_json(&self, path: &str) -> Result<Object, String> {
        let data = self.checked(wreq::Method::GET, path, None).await?;
        json_object(&data)
    }

    pub async fn get_config(&self) -> Result<Object, String> {
        self.get_json("/admin/v0/config/effective").await
    }

    pub async fn config_for_edit(&self) -> Result<(Object, u64), String> {
        let response = self
            .exchange(wreq::Method::GET, "/admin/v0/config/effective", None, None)
            .await?;
        if response.status != 200 {
            return Err(self.http_error(response.status, &response.body));
        }
        Ok((
            json_object(&response.body)?,
            response.revision.ok_or("effective configuration has no revision")?,
        ))
    }

    pub async fn get_auth_files(&self) -> Result<Vec<Object>, String> {
        extract_list(&self.get_json("/admin/v0/credentials").await?, "credentials")
    }

    pub async fn toggle_auth_file(&self, file: &AuthFile, disabled: bool) -> Result<(), String> {
        self.patch_auth_file_fields(file, vec![("disabled", disabled.into())])
            .await
    }

    pub async fn patch_auth_file_fields(&self, file: &AuthFile, fields: Vec<(&str, Value)>) -> Result<(), String> {
        let fields: Object = fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect();
        let body = Value::Object(fields).to_string();
        let answer = self
            .exchange(wreq::Method::PATCH, &file.path(), Some(body), Some(&file.hash))
            .await?;
        if answer.status >= 400 {
            return Err(self.http_error(answer.status, &answer.body));
        }
        Ok(())
    }

    pub async fn refresh_auth_file(&self, file: &AuthFile) -> Result<(), String> {
        let path = format!("{}/refresh", file.path());
        self.checked(wreq::Method::POST, &path, Some(String::new())).await?;
        Ok(())
    }

    /// The newest `limit` lines, or those written since the place `marker` names.
    pub async fn get_logs(&self, marker: Option<&str>, limit: usize) -> Result<LogPage, String> {
        let mut path = format!("/admin/v0/logs?limit={limit}");
        if let Some(marker) = marker {
            path = format!("{path}&marker={marker}");
        }
        let page = self.get_json(&path).await?;
        let lines = match page.get("lines") {
            Some(lines) => serde_json::from_value(lines.clone()).map_err(|_| INVALID_ANSWER)?,
            None => Vec::new(),
        };
        // Only the marker is taken from the `next` link, so the link cannot send the key
        // anywhere else.
        let marker = page
            .get("links")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|link| link["rel"] == "next")
            .find_map(|link| {
                let (_, query) = link["href"].as_str()?.split_once('?')?;
                query.split('&').find_map(|pair| pair.strip_prefix("marker="))
            })
            .map(str::to_owned);
        let reset = page.get("marker_reset").and_then(Value::as_bool).unwrap_or(false);
        Ok(LogPage { lines, marker, reset })
    }

    pub async fn get_client_keys(&self) -> Result<Vec<ClientKey>, String> {
        extract_list(
            &self.get_json("/admin/v0/config/resources/client-key").await?,
            "resources",
        )?
        .into_iter()
        .map(|item| {
            let id = item.get("id").and_then(Value::as_str).ok_or("missing client-key id")?;
            let rev = item
                .get("rev")
                .and_then(Value::as_u64)
                .ok_or("missing client-key revision")?;
            Ok(ClientKey { id: id.to_owned(), rev })
        })
        .collect()
    }

    pub async fn add_client_key(&self, key: &str) -> Result<(), String> {
        if key == "$secret" {
            return Err("enter a new client key".into());
        }
        let id = format!(
            "tui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| e.to_string())?
                .as_nanos()
        );
        let body = serde_json::json!({"ops": [{"op": "put", "kind": "client-key", "id": id, "spec": {"key": key}, "if_absent": true}]}).to_string();
        self.apply(body).await
    }

    pub async fn edit_client_key(&self, key: &ClientKey, value: &str) -> Result<(), String> {
        if value == "$secret" {
            return Err("enter a new client key".into());
        }
        let body = serde_json::json!({"ops": [{"op": "patch", "kind": "client-key", "id": key.id, "patch": {"key": value}, "if_rev": key.rev}]}).to_string();
        self.apply(body).await
    }

    pub async fn delete_client_key(&self, key: &ClientKey) -> Result<(), String> {
        let body =
            serde_json::json!({"ops": [{"op": "delete", "kind": "client-key", "id": key.id, "if_rev": key.rev}]})
                .to_string();
        self.apply(body).await
    }

    /// Copy explicitly reveals one secret; ordinary reads never disclose key material.
    pub async fn reveal_client_key(&self, key: &ClientKey) -> Result<String, String> {
        let export = self.get_json("/admin/v0/config/export?include_secrets=true").await?;
        let resources = extract_list(&export, "resources")?;
        let resource = resources
            .iter()
            .find(|r| {
                r.get("kind").and_then(Value::as_str) == Some("client-key")
                    && r.get("id").and_then(Value::as_str) == Some(key.id.as_str())
            })
            .ok_or("client key no longer exists")?;
        let value = resource
            .get("spec")
            .and_then(|v| v.get("key"))
            .and_then(Value::as_str)
            .filter(|v| *v != "$secret")
            .ok_or("client key was not revealed")?;
        Ok(value.to_owned())
    }

    /// Starts a sign-in whose callback this machine may take; the started one.
    pub async fn start_sign_in(&self, provider: &str) -> Result<Object, String> {
        let body = serde_json::json!({"provider": provider, "webui": true}).to_string();
        let data = self
            .checked(wreq::Method::POST, "/admin/v0/sign-ins", Some(body))
            .await?;
        json_object(&data)
    }

    /// The status and the error of a sign-in. One the server no longer has is a failed one.
    pub async fn sign_in_status(&self, id: &str) -> Result<(String, String), String> {
        let path = format!("/admin/v0/sign-ins/{}", segment(id));
        let (code, data) = self.request(wreq::Method::GET, &path, None).await?;
        if code == 404 {
            return Ok(("failed".into(), "unknown or expired sign-in".into()));
        }
        if code >= 400 {
            return Err(self.http_error(code, &data));
        }
        let sign_in = json_object(&data)?;
        let text = |k: &str| sign_in.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
        let error = text("error");
        let shown = ck_provider::redact::urls_in(&error);
        Ok((text("status"), self.without_key(&error, &shown)))
    }

    pub async fn cancel_sign_in(&self, id: &str) -> Result<(), String> {
        let path = format!("/admin/v0/sign-ins/{}", segment(id));
        self.checked(wreq::Method::DELETE, &path, None).await?;
        Ok(())
    }

    /// Hands the sign-in the address the browser ended on.
    pub async fn submit_sign_in_callback(&self, id: &str, redirect_url: &str) -> Result<(), String> {
        let path = format!("/admin/v0/sign-ins/{}/callback", segment(id));
        let body = serde_json::json!({"redirect_url": redirect_url}).to_string();
        self.checked(wreq::Method::POST, &path, Some(body)).await?;
        Ok(())
    }
}

fn json_object(data: &[u8]) -> Result<Object, String> {
    serde_json::from_slice(data).map_err(|_| INVALID_ANSWER.to_owned())
}

pub(super) fn key_list(cfg: &Object, family: &str) -> Vec<Object> {
    let providers = value_at(cfg, &format!("api-keys/{family}"));
    let mut keys = Vec::new();
    for provider in providers.and_then(Value::as_array).into_iter().flatten() {
        let Some(entry) = provider.as_object() else { continue };
        if family == "openai-compatibility" {
            keys.push(entry.clone());
            continue;
        }
        for key in entry.get("keys").and_then(Value::as_array).into_iter().flatten() {
            let mut item = entry.clone();
            if let Some(key) = key.as_object() {
                item.extend(key.clone());
            }
            keys.push(item);
        }
    }
    keys
}

pub fn value_at<'a>(cfg: &'a Object, path: &str) -> Option<&'a Value> {
    let (head, rest) = path.split_once('/').unwrap_or((path, ""));
    let mut value = cfg.get(head)?;
    for part in rest.split('/').filter(|part| !part.is_empty()) {
        value = value.get(part)?;
    }
    Some(value)
}

/// The innermost cause of a request error.
fn cause(e: &wreq::Error) -> String {
    let mut cause: &dyn std::error::Error = e;
    while let Some(next) = cause.source() {
        cause = next;
    }
    cause.to_string()
}

/// The objects listed under `key`; a missing or null member is no list.
fn extract_list(wrapper: &Object, key: &str) -> Result<Vec<Object>, String> {
    match wrapper.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(list) => serde_json::from_value(list.clone()).map_err(|_| INVALID_ANSWER.to_owned()),
    }
}

#[cfg(test)]
mod tests;
